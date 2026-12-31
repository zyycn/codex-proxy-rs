//! 验证并发等待队列的容量、顺序、优先级、超时与取消回收

use std::time::{Duration, Instant, SystemTime};

use futures::{FutureExt, executor::block_on};
use gateway_core::concurrency::{
    CapacityWait, ConcurrencyQueuePolicy, ConcurrencyWaitBudget, ConcurrencyWaitQueue,
    QueueRejection, WaitPriority,
};
use tokio::time::{advance, timeout};

async fn wait_for_recheck<F: Future>(millis: u64, future: F) -> F::Output {
    let mut pending = std::pin::pin!(future);
    assert!(pending.as_mut().now_or_never().is_none());
    advance(Duration::from_millis(millis - 1)).await;
    assert!(pending.as_mut().now_or_never().is_none());
    // 最后一毫秒由队列定时器唤醒，外层超时只能防止测试挂起
    let before = tokio::time::Instant::now();
    let result = timeout(Duration::from_millis(2), pending)
        .await
        .expect("队列定时器未唤醒等待者");
    assert_eq!(before.elapsed(), Duration::from_millis(1));
    result
}

#[test]
fn waiting_is_bounded_per_owner_and_cancelled_head_wakes_the_next_request() {
    block_on(async {
        let queue = ConcurrencyWaitQueue::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        let first = queue.enqueue(&["key_a"], 2, deadline).unwrap();
        let second = queue.enqueue(&["key_a"], 2, deadline).unwrap();
        assert!(matches!(
            queue.enqueue(&["key_a"], 2, deadline),
            Err(QueueRejection::Full)
        ));
        let independent = queue.enqueue(&["key_b"], 2, deadline).unwrap();
        assert!(second.turn().now_or_never().is_none());
        independent.turn().await.unwrap();
        first.turn().await.unwrap();
        drop(first);
        second.turn().await.unwrap();
        drop(second);
        assert!(!queue.has_waiters(&"key_a"));
    });
}

#[test]
fn capacity_notifications_only_wake_the_matching_head_and_coalesce_between_retries() {
    use std::sync::Arc;
    use std::task::{Context, Wake, Waker};

    struct WakeCounter(std::sync::atomic::AtomicUsize);
    impl Wake for WakeCounter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    let queue = ConcurrencyWaitQueue::default();
    let deadline = Instant::now() + Duration::from_secs(2);
    let head = queue.enqueue(&["a"], 2, deadline).unwrap();
    let next = queue.enqueue(&["a"], 2, deadline).unwrap();
    let other = queue.enqueue(&["b"], 2, deadline).unwrap();
    let counter = Arc::new(WakeCounter(Default::default()));
    let waker = Waker::from(counter.clone());
    let mut cx = Context::from_waker(&waker);
    let mut retry = std::pin::pin!(head.retry());
    let mut second = std::pin::pin!(next.retry());
    let mut independent = std::pin::pin!(other.retry());
    assert!(retry.as_mut().poll(&mut cx).is_pending());
    assert!(second.as_mut().poll(&mut cx).is_pending());
    assert!(independent.as_mut().poll(&mut cx).is_pending());

    queue.notify_capacity_available(&"a");
    assert_eq!(counter.0.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(retry.as_mut().poll(&mut cx), std::task::Poll::Ready(Ok(())));
    assert!(second.as_mut().poll(&mut cx).is_pending());
    assert!(independent.as_mut().poll(&mut cx).is_pending());

    queue.notify_capacity_available(&"a");
    queue.notify_capacity_available(&"a");
    assert_eq!(head.retry().now_or_never(), Some(Ok(())));
    assert!(head.retry().now_or_never().is_none());
}

#[test]
fn cancelling_a_head_during_local_broadcast_promotes_its_successor_once() {
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Wake, Waker};

    use gateway_core::concurrency::{LocalCapacityNotifications, WaitTicket};

    struct CancelHead(Mutex<Option<WaitTicket<&'static str>>>);

    impl Wake for CancelHead {
        fn wake(self: Arc<Self>) {
            drop(self.0.lock().unwrap().take());
        }
    }

    let notifications = LocalCapacityNotifications::default();
    let first = notifications.subscribe();
    let second = notifications.subscribe();
    let deadline = Instant::now() + Duration::from_secs(5);
    let cancelled = second.enqueue(&["account"], 3, deadline).unwrap();
    let next = second.enqueue(&["account"], 3, deadline).unwrap();
    let tail = second.enqueue(&["account"], 3, deadline).unwrap();
    {
        // 广播已选定两个队首，在唤醒回调内同步取消另一队首，后继尚未注册唤醒器
        let head = first.enqueue(&["account"], 1, deadline).unwrap();
        let waker = Waker::from(Arc::new(CancelHead(Mutex::new(Some(cancelled)))));
        let mut cx = Context::from_waker(&waker);
        let mut retry = std::pin::pin!(head.retry());
        assert!(retry.as_mut().poll(&mut cx).is_pending());
        notifications.notify_capacity_available(&"account");
        assert_eq!(next.retry().now_or_never(), Some(Ok(())));
        assert!(next.retry().now_or_never().is_none());
        assert!(tail.turn().now_or_never().is_none());
        assert_eq!(retry.as_mut().poll(&mut cx), std::task::Poll::Ready(Ok(())));
    }

    // 旧订阅失效后，下一次释放仍须到达存活队列的新队首
    drop(first);
    notifications.notify_capacity_available(&"account");
    assert_eq!(next.retry().now_or_never(), Some(Ok(())));
    assert!(tail.turn().now_or_never().is_none());
}

#[test]
fn release_between_capacity_read_and_first_enqueue_only_rechecks_the_new_head_once() {
    let queue = ConcurrencyWaitQueue::default();
    let budget = ConcurrencyWaitBudget::default();
    let make_wait = || {
        CapacityWait::new(
            &queue,
            ConcurrencyQueuePolicy {
                max_waiting: 2,
                timeout: Duration::from_secs(5),
            },
            None,
            &budget,
        )
    };
    let mut first = make_wait();
    let mut second = make_wait();
    queue.notify_capacity_available(&"account");
    assert_eq!(first.wait(&["account"]).now_or_never(), Some(Ok(())));
    assert!(first.wait(&["account"]).now_or_never().is_none());
    assert!(second.wait(&["account"]).now_or_never().is_none());
    assert!(!second.can_try(&"account"));
    assert!(first.can_try(&"account"));
}

#[test]
fn changing_queues_rechecks_an_intervening_release_but_not_its_own_departure() {
    let queue = ConcurrencyWaitQueue::default();
    let budget = ConcurrencyWaitBudget::default();
    let mut waiting = CapacityWait::new(
        &queue,
        ConcurrencyQueuePolicy {
            max_waiting: 2,
            timeout: Duration::from_secs(5),
        },
        None,
        &budget,
    );
    assert!(!waiting.may_block());
    assert!(waiting.wait(&["a"]).now_or_never().is_none());
    assert!(waiting.may_block());
    queue.notify_capacity_available(&"a");
    assert_eq!(waiting.wait(&["a"]).now_or_never(), Some(Ok(())));
    // A 复查期间 B 已释放，换队后应立即重查一次
    queue.notify_capacity_available(&"b");
    assert_eq!(waiting.wait(&["b"]).now_or_never(), Some(Ok(())));
    assert!(!queue.has_waiters(&"a"));
    assert!(queue.has_waiters(&"b"));
    // 换队会主动退出旧队首，单凭这个动作不能在 A 与 B 间连续重试
    assert!(waiting.wait(&["a"]).now_or_never().is_none());
    assert!(waiting.wait(&["b"]).now_or_never().is_none());
    // 还没等到首次复查就取消等待 future，继续复用同一预算换队
    queue.notify_capacity_available(&"a");
    assert_eq!(waiting.wait(&["a"]).now_or_never(), Some(Ok(())));
    assert!(waiting.wait(&["a"]).now_or_never().is_none());
}

#[test]
fn head_exit_before_enqueue_or_before_poll_triggers_only_one_recheck() {
    let queue = ConcurrencyWaitQueue::default();
    let deadline = Instant::now() + Duration::from_secs(5);
    let first = queue.enqueue(&["account"], 2, deadline).unwrap();
    let budget = ConcurrencyWaitBudget::default();
    let mut arriving = CapacityWait::new(
        &queue,
        ConcurrencyQueuePolicy {
            max_waiting: 2,
            timeout: Duration::from_secs(5),
        },
        None,
        &budget,
    );
    assert!(!arriving.can_try(&"account"));
    drop(first);
    assert_eq!(arriving.wait(&["account"]).now_or_never(), Some(Ok(())));
    assert!(arriving.wait(&["account"]).now_or_never().is_none());

    let promoted = queue.enqueue(&["account"], 2, deadline).unwrap();
    drop(arriving);
    assert_eq!(promoted.retry().now_or_never(), Some(Ok(())));
    assert!(promoted.retry().now_or_never().is_none());

    let polled = queue.enqueue(&["account"], 2, deadline).unwrap();
    drop(promoted);
    assert_eq!(polled.turn().now_or_never(), Some(Ok(())));
    assert!(polled.retry().now_or_never().is_none());
}

#[test]
fn cancelling_a_middle_waiter_preserves_fifo_and_reclaims_capacity() {
    block_on(async {
        let queue = ConcurrencyWaitQueue::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        let head = queue.enqueue(&["account"], 3, deadline).unwrap();
        let cancelled = queue.enqueue(&["account"], 3, deadline).unwrap();
        let next = queue.enqueue(&["account"], 3, deadline).unwrap();
        drop(cancelled);
        let tail = queue.enqueue(&["account"], 3, deadline).unwrap();
        drop(head);
        next.turn().await.unwrap();
        assert!(tail.turn().now_or_never().is_none());
        drop(next);
        tail.turn().await.unwrap();
    });
}

#[test]
fn non_head_waiters_resume_on_promotion_without_waiting_for_the_recheck_timer() {
    for periodic in [false, true] {
        let queue = ConcurrencyWaitQueue::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        let head = queue.enqueue(&["account"], 2, deadline).unwrap();
        let budget = ConcurrencyWaitBudget::default();
        let mut waiting = CapacityWait::new(
            &queue,
            ConcurrencyQueuePolicy {
                max_waiting: 2,
                timeout: Duration::from_secs(2),
            },
            None,
            &budget,
        )
        .with_periodic_recheck(periodic);
        assert!(waiting.wait(&["account"]).now_or_never().is_none());
        assert_eq!(waiting.queued_key(), Some(&"account"));
        let retry = waiting.wait(&["account"]);
        futures::pin_mut!(retry);
        assert!(retry.as_mut().now_or_never().is_none());
        drop(head);
        assert_eq!(retry.as_mut().now_or_never(), Some(Ok(())));
    }
}

#[tokio::test(start_paused = true)]
async fn non_head_binding_rechecks_preserve_position_and_shared_deadline() {
    let queue = ConcurrencyWaitQueue::default();
    let head = queue
        .enqueue(&["account"], 2, Instant::now() + Duration::from_secs(2))
        .unwrap();
    let budget = ConcurrencyWaitBudget::default();
    let mut waiting = CapacityWait::new(
        &queue,
        ConcurrencyQueuePolicy {
            max_waiting: 2,
            timeout: Duration::from_millis(750),
        },
        None,
        &budget,
    )
    .with_periodic_recheck(true);
    wait_for_recheck(500, waiting.wait(&["account"]))
        .await
        .unwrap();
    assert_eq!(waiting.queued_key(), Some(&"account"));
    assert!(!waiting.can_try(&"account"));
    assert!(matches!(
        queue.enqueue(&["account"], 2, Instant::now() + Duration::from_secs(2)),
        Err(QueueRejection::Full)
    ));
    assert_eq!(
        wait_for_recheck(250, waiting.wait(&["account"])).await,
        Err(QueueRejection::Timeout)
    );
    assert_eq!(waiting.elapsed(), Duration::from_millis(750));
    drop((head, waiting));
    assert!(!queue.has_waiters(&"account"));
}

#[test]
fn wait_deadline_applies_before_and_after_becoming_head() {
    block_on(async {
        let queue = ConcurrencyWaitQueue::default();
        let deadline = Instant::now() + Duration::from_millis(20);
        let head = queue.enqueue(&["account"], 2, deadline).unwrap();
        let tail = queue.enqueue(&["account"], 2, deadline).unwrap();
        assert_eq!(tail.turn().await, Err(QueueRejection::Timeout));
        assert_eq!(head.turn().await, Err(QueueRejection::Timeout));
        drop((head, tail));
        assert!(!queue.has_waiters(&"account"));
    });
}

#[test]
fn a_full_account_queue_does_not_prevent_waiting_on_another_eligible_account() {
    let queue = ConcurrencyWaitQueue::default();
    let deadline = Instant::now() + Duration::from_secs(2);
    let _first = queue.enqueue(&["a"], 1, deadline).unwrap();
    let second = queue.enqueue(&["a", "b"], 1, deadline).unwrap();
    assert_eq!(*second.key(), "b");
    assert!(matches!(
        queue.enqueue(&["a", "b"], 1, deadline),
        Err(QueueRejection::Full)
    ));
}

#[test]
fn request_deadline_bounds_waiting_and_dropped_future_releases_its_ticket() {
    block_on(async {
        let queue = ConcurrencyWaitQueue::default();
        let policy = ConcurrencyQueuePolicy {
            max_waiting: 1,
            timeout: Duration::from_secs(30),
        };
        let budget = ConcurrencyWaitBudget::default();
        let mut waiting = CapacityWait::new(
            &queue,
            policy,
            SystemTime::now() + Duration::from_millis(20),
            &budget,
        );
        assert_eq!(waiting.wait(&["a"]).await, Err(QueueRejection::Timeout));
        drop(waiting);
        assert!(!queue.has_waiters(&"a"));

        let budget = ConcurrencyWaitBudget::default();
        let mut waiting = CapacityWait::new(
            &queue,
            policy,
            SystemTime::now() + Duration::from_secs(2),
            &budget,
        );
        assert!(waiting.wait(&["a"]).now_or_never().is_none());
        assert!(queue.has_waiters(&"a"));
        drop(waiting);
        assert!(!queue.has_waiters(&"a"));
    });
}

#[tokio::test(start_paused = true)]
async fn account_reselection_and_retries_share_the_account_wait_budget() {
    let accounts = ConcurrencyWaitQueue::default();
    let policy = ConcurrencyQueuePolicy {
        max_waiting: 1,
        timeout: Duration::from_millis(300),
    };
    let budget = ConcurrencyWaitBudget::default();
    let mut first = CapacityWait::new(&accounts, policy, None, &budget);
    wait_for_recheck(100, first.wait(&["first_account"]))
        .await
        .unwrap();
    drop(first);

    // 更换账号后仍在原截止时间超时，独立请求此时可继续等待
    let next_attempt_budget = budget.clone();
    let mut next = CapacityWait::new(&accounts, policy, None, &next_attempt_budget);
    advance(Duration::from_millis(200)).await;
    assert_eq!(
        next.wait(&["account"]).now_or_never(),
        Some(Err(QueueRejection::Timeout))
    );
    assert!(!accounts.has_waiters(&"account"));

    let independent_budget = ConcurrencyWaitBudget::default();
    let mut independent = CapacityWait::new(&accounts, policy, None, &independent_budget);
    wait_for_recheck(100, independent.wait(&["account"]))
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn creating_a_waiter_does_not_start_the_budget_before_queueing() {
    let queue = ConcurrencyWaitQueue::default();
    let policy = ConcurrencyQueuePolicy {
        max_waiting: 1,
        timeout: Duration::from_millis(300),
    };
    let budget = ConcurrencyWaitBudget::default();
    let mut waiting = CapacityWait::new(&queue, policy, None, &budget);
    advance(policy.timeout).await;
    wait_for_recheck(100, waiting.wait(&["account"]))
        .await
        .unwrap();
}

#[test]
fn reading_local_depths_aggregates_live_selectors_without_advancing_waiters() {
    let pool = gateway_core::concurrency::LocalCapacityNotifications::default();
    let a = pool.subscribe();
    let b = pool.subscribe();
    let deadline = Instant::now() + Duration::from_secs(2);
    let head = a.enqueue(&["a"], 2, deadline).unwrap();
    let next = a.enqueue(&["a"], 2, deadline).unwrap();
    let other = b.enqueue(&["a"], 1, deadline).unwrap();
    assert_eq!(block_on(a.depths(&["a", "b"])).unwrap(), [2, 0]);
    assert_eq!(pool.depths(&["b", "a"]), [0, 3]);
    assert!(next.turn().now_or_never().is_none());
    drop((other, b, head));
    assert_eq!(pool.depths(&["a"]), [1]);
    block_on(next.turn()).unwrap();
    drop(next);
    assert_eq!(pool.depths(&["a"]), [0]);
}

#[test]
fn custom_priority_reads_live_counts_and_preserves_limits_and_fifo() {
    block_on(async {
        let queue = ConcurrencyWaitQueue::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        let head = queue.enqueue(&["a"], 2, deadline).unwrap();
        let mut observed = Vec::new();
        let tail = queue
            .enqueue_with_priority(&["a", "b"], 2, deadline, |key, count| {
                observed.push((*key, count));
                if *key == "a" { 10.0 } else { 0.0 }
            })
            .unwrap();
        assert_eq!(observed, [("a", 1), ("b", 0)]);
        assert_eq!(*tail.key(), "a");
        assert!(tail.turn().now_or_never().is_none());
        // 满队列不参与评分，不能因偏好而突破上限
        let fallback = queue
            .enqueue_with_priority(&["a", "b"], 2, deadline, |key, count| {
                assert_eq!((*key, count), ("b", 0));
                0.0
            })
            .unwrap();
        assert_eq!(*fallback.key(), "b");
        drop(head);
        tail.turn().await.unwrap();
        drop((tail, fallback));
        let tie = queue
            .enqueue_with_priority(&["b", "a"], 2, deadline, |_, _| 1.0)
            .unwrap();
        assert_eq!(*tie.key(), "b");
    });
}

#[test]
fn changed_scores_keep_existing_position_until_account_becomes_ineligible() {
    block_on(async {
        let queue = ConcurrencyWaitQueue::default();
        let budget = ConcurrencyWaitBudget::default();
        let policy = ConcurrencyQueuePolicy {
            max_waiting: 1,
            timeout: Duration::from_secs(2),
        };
        let mut waiting = CapacityWait::new(
            &queue,
            policy,
            SystemTime::now() + Duration::from_secs(2),
            &budget,
        );
        waiting
            .wait_with_priority(&["a", "b"], |key, _| if *key == "a" { 1.0 } else { 0.0 })
            .await
            .unwrap();
        waiting
            .wait_with_priority(&["a", "b"], |_, _| {
                panic!("existing ticket must not be rescored")
            })
            .await
            .unwrap();
        assert!(queue.has_waiters(&"a"));
        assert!(!queue.has_waiters(&"b"));
        waiting
            .wait_with_priority(&["b"], |_, _| 1.0)
            .await
            .unwrap();
        assert!(!queue.has_waiters(&"a"));
        assert!(queue.has_waiters(&"b"));
        drop(waiting);
        assert!(!queue.has_waiters(&"b"));
    });
}

#[test]
fn high_priority_waiters_go_ahead_of_normal_waiters_and_keep_fifo_among_themselves() {
    block_on(async {
        let queue = ConcurrencyWaitQueue::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        let policy = ConcurrencyQueuePolicy {
            max_waiting: 2,
            timeout: Duration::from_secs(2),
        };
        let request_deadline = SystemTime::now() + Duration::from_secs(2);
        let first_normal = queue.enqueue(&["a"], 2, deadline).unwrap();
        let second_normal = queue.enqueue(&["a"], 2, deadline).unwrap();

        let normal_budget = ConcurrencyWaitBudget::default();
        let normal = CapacityWait::new(&queue, policy, request_deadline, &normal_budget);
        let first_budget = ConcurrencyWaitBudget::default();
        let mut first_high = CapacityWait::new(&queue, policy, request_deadline, &first_budget)
            .with_priority(WaitPriority::High);
        // 只有普通等待者时，高优先级请求可以直接尝试租约，普通请求仍须排队
        assert!(first_high.can_try(&"a"));
        assert!(!normal.can_try(&"a"));

        // 普通等待者已占满单队列上限，高优先级仍可入队并直接成为队首
        first_high.wait(&["a"]).await.unwrap();
        let second_budget = ConcurrencyWaitBudget::default();
        let mut second_high = CapacityWait::new(&queue, policy, request_deadline, &second_budget)
            .with_priority(WaitPriority::High);
        assert!(!second_high.can_try(&"a"));
        assert!(second_high.wait(&["a"]).now_or_never().is_none());
        assert!(first_normal.turn().now_or_never().is_none());

        drop(first_high);
        second_high.wait(&["a"]).await.unwrap();
        assert!(first_normal.turn().now_or_never().is_none());
        drop(second_high);
        first_normal.turn().await.unwrap();
        drop(first_normal);
        second_normal.turn().await.unwrap();
    });
}

#[test]
fn displaced_normal_head_yields_its_lease_attempt_until_high_priority_waiters_leave() {
    block_on(async {
        let queue = ConcurrencyWaitQueue::default();
        let policy = ConcurrencyQueuePolicy {
            max_waiting: 2,
            timeout: Duration::from_secs(2),
        };
        let deadline = SystemTime::now() + Duration::from_secs(2);
        let normal_budget = ConcurrencyWaitBudget::default();
        let high_budget = ConcurrencyWaitBudget::default();
        let mut normal = CapacityWait::new(&queue, policy, deadline, &normal_budget);
        normal.wait(&["account"]).await.unwrap();
        assert!(normal.can_try(&"account"));

        // 普通队首已经开始重读容量，尚未取得租约时被高优先级请求插队
        let mut high = CapacityWait::new(&queue, policy, deadline, &high_budget)
            .with_priority(WaitPriority::High);
        high.wait(&["account"]).await.unwrap();
        assert!(!normal.can_try(&"account"));
        assert!(high.can_try(&"account"));
        assert!(normal.wait(&["account"]).now_or_never().is_none());

        // 审批取消也必须恢复原队首的资格，不能丢失其等待位置
        drop(high);
        normal.wait(&["account"]).await.unwrap();
        assert!(normal.can_try(&"account"));
        drop(normal);
        assert!(!queue.has_waiters(&"account"));
    });
}

#[test]
fn high_priority_waiters_still_require_queueing_to_be_enabled() {
    block_on(async {
        let queue = ConcurrencyWaitQueue::<&str>::default();
        let policy = ConcurrencyQueuePolicy {
            max_waiting: 0,
            timeout: Duration::from_secs(2),
        };
        let budget = ConcurrencyWaitBudget::default();
        let mut waiting = CapacityWait::new(
            &queue,
            policy,
            SystemTime::now() + Duration::from_secs(2),
            &budget,
        )
        .with_priority(WaitPriority::High);
        assert_eq!(waiting.wait(&["a"]).await, Err(QueueRejection::Full));
        assert!(!queue.has_waiters(&"a"));
    });
}
