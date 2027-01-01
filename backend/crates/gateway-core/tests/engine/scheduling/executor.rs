//! 验证调度执行器在争用、复核、取消和绑定冲突中的队位与租约所有权

use std::{
    num::NonZeroU32,
    pin::pin,
    time::{Duration, Instant},
};

use futures::{FutureExt, channel::oneshot, executor::block_on, future::BoxFuture, poll};
use gateway_core::{
    concurrency::QueueRejection,
    engine::{
        policy::{AccountScheduleDecision, AccountScheduleRule},
        scheduling::{ScheduleError, Scope, schedule},
    },
    provider_ports::{
        ProviderLeaseAcquisition::{Acquired, Busy},
        ProviderLeaseGuard, ProviderStoreError,
    },
};
use tokio::time::{advance, timeout};

use super::{Adapter, Pool, Scheduler, Step, id};

fn delay(account: &str, ms: u32) -> AccountScheduleRule {
    AccountScheduleRule::Delay {
        account_id: id(account),
        delay_ms: NonZeroU32::new(ms).unwrap(),
    }
}

fn exclude(account: &str) -> AccountScheduleRule {
    AccountScheduleRule::Exclude {
        account_id: id(account),
    }
}

fn score(account: &str, score: u8) -> AccountScheduleRule {
    AccountScheduleRule::Score {
        account_id: id(account),
        score,
    }
}

#[test]
fn contention_reprojects_busy_accounts_and_uses_only_the_new_scores() {
    let pool = Pool::new(vec![Busy { retry_after: None }, Acquired(Box::new(()))]);
    let scheduler = Scheduler::new(vec![
        AccountScheduleDecision::Delegate {
            rules: vec![score("a", 99), score("c", 100)],
        },
        AccountScheduleDecision::Delegate {
            rules: vec![score("c", 100), score("b", 1)],
        },
    ]);
    let policy = scheduler.policy();
    let mut input = pool.input();
    input.request_policy = Some(&policy);
    let adapter = Adapter(|_: Scope<'_>| pool.snapshot(&[("a", 0), ("b", 0), ("c", 0)]));
    assert_eq!(block_on(schedule(input, adapter)).unwrap().value, id("b"));
    assert_eq!(*pool.attempts.lock().unwrap(), [id("c"), id("b")]);
    let calls = scheduler.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].candidates()[2].available());
    assert_eq!(calls[1].candidates()[2].account_id(), &id("c"));
    assert!(!calls[1].candidates()[2].available());
}

#[test]
fn scores_do_not_jump_an_existing_queue_or_change_the_wait_target() {
    block_on(async {
        let pool = Pool::new(vec![Acquired(Box::new(()))]);
        let ahead = pool
            .queue
            .enqueue(&[id("b")], 1, Instant::now() + Duration::from_secs(5))
            .unwrap();
        let scheduler = Scheduler::new(vec![
            AccountScheduleDecision::Delegate {
                rules: vec![score("b", 100)],
            };
            2
        ]);
        let policy = scheduler.policy();
        let mut input = pool.input();
        input.request_policy = Some(&policy);
        let adapter = Adapter(|scope: Scope<'_>| {
            pool.snapshot(&[("a", u32::from(scope.queued.is_none())), ("b", 0)])
        });
        let mut selection = pin!(schedule(input, adapter));
        assert!(poll!(&mut selection).is_pending());
        assert!(pool.attempts.lock().unwrap().is_empty());
        assert!(pool.queue.has_waiters(&id("a")));
        pool.queue.notify_capacity_available(&id("a"));
        assert_eq!(selection.await.unwrap().value, id("a"));
        assert_eq!(*pool.attempts.lock().unwrap(), [id("a")]);
        assert!(pool.queue.has_waiters(&id("b")));
        drop(ahead);
    });
}

#[test]
fn mixed_rules_are_reevaluated_after_contention_before_choosing_a_queue() {
    block_on(async {
        let pool = Pool::new(vec![Busy { retry_after: None }, Acquired(Box::new(()))]);
        let scheduler = Scheduler::new(vec![
            AccountScheduleDecision::Delegate {
                rules: vec![exclude("a"), delay("b", 60_000)],
            },
            AccountScheduleDecision::Delegate {
                rules: vec![exclude("a"), exclude("c")],
            },
            AccountScheduleDecision::Delegate { rules: vec![] },
        ]);
        let policy = scheduler.policy();
        let mut input = pool.input();
        input.request_policy = Some(&policy);
        let adapter = Adapter(|_: Scope<'_>| pool.snapshot(&[("a", 0), ("b", 0), ("c", 0)]));
        let mut selection = pin!(schedule(input, adapter));

        assert!(poll!(&mut selection).is_pending());
        assert_eq!(*pool.attempts.lock().unwrap(), [id("c")]);
        assert_eq!(
            pool.queue
                .depths(&[id("a"), id("b"), id("c")])
                .await
                .unwrap(),
            [0, 1, 0]
        );
        {
            let calls = scheduler.calls.lock().unwrap();
            assert_eq!(calls.len(), 2);
            let available = calls[1]
                .candidates()
                .iter()
                .map(|candidate| (candidate.account_id(), candidate.available()))
                .collect::<Vec<_>>();
            assert_eq!(
                available,
                [(&id("a"), true), (&id("b"), false), (&id("c"), false)]
            );
        }

        pool.queue.notify_capacity_available(&id("b"));
        assert_eq!(selection.await.unwrap().value, id("a"));
        assert_eq!(*pool.attempts.lock().unwrap(), [id("c"), id("a")]);
        assert!(!pool.queue.has_waiters(&id("b")));
    });
}

#[test]
fn contention_tries_each_remaining_account_and_keeps_the_shortest_retry_after() {
    let short = Duration::from_secs(2);
    let pool = Pool::new(vec![
        Busy {
            retry_after: Some(Duration::from_secs(8)),
        },
        Busy {
            retry_after: Some(short),
        },
        Busy {
            retry_after: Some(Duration::from_secs(5)),
        },
    ]);
    let mut input = pool.input();
    input.queue_policy.max_waiting = 0;
    let adapter = Adapter(|_: Scope<'_>| pool.snapshot(&[("a", 0), ("b", 0), ("c", 0)]));
    let result = block_on(schedule(input, adapter));
    assert!(
        matches!(result, Err(ScheduleError::Capacity { retry_after: Some(delay) }) if delay == short)
    );
    assert_eq!(*pool.attempts.lock().unwrap(), [id("a"), id("b"), id("c")]);
}

#[test]
fn strict_affinity_waits_for_the_bound_account_and_expands_before_admission() {
    block_on(async {
        let pool = Pool::new(vec![Acquired(Box::new(()))]);
        let mut reads = 0;
        let adapter = Adapter(|scope: Scope<'_>| {
            reads += 1;
            let mut snapshot = match reads {
                1 => pool.snapshot(&[("a", 1), ("b", 0)]),
                2 => {
                    assert_eq!(scope.queued, Some(&id("a")));
                    let mut local = pool.snapshot(&[("a", 0)]);
                    local.queued_only = Some(id("a"));
                    local
                }
                3 => {
                    assert!(scope.full);
                    assert_eq!(scope.queued, Some(&id("a")));
                    pool.snapshot(&[("a", 0), ("b", 0)])
                }
                _ => panic!("全池复核完成后应立即准入"),
            };
            snapshot.ownership.bound = Some(id("a"));
            snapshot.context.preferred_account = Some(id("a"));
            snapshot
        });
        let mut selection = Box::pin(schedule(pool.input(), adapter));
        assert!(poll!(&mut selection).is_pending());
        assert!(pool.queue.has_waiters(&id("a")));
        assert!(pool.attempts.lock().unwrap().is_empty());
        pool.queue.notify_capacity_available(&id("a"));
        assert_eq!(selection.await.unwrap().value, id("a"));
        assert_eq!(*pool.attempts.lock().unwrap(), [id("a")]);
        assert!(!pool.queue.has_waiters(&id("a")));
        assert_eq!(reads, 3);
    });
}

#[test]
fn pinned_account_limits_both_the_plugin_projection_and_the_wait_position() {
    block_on(async {
        let pool = Pool::new(vec![Acquired(Box::new(()))]);
        let scheduler = Scheduler::new(vec![
            AccountScheduleDecision::Delegate {
                rules: vec![score("b", 100)],
            };
            2
        ]);
        let policy = scheduler.policy();
        let mut input = pool.input();
        input.request_policy = Some(&policy);
        let adapter = Adapter(|scope: Scope<'_>| {
            let in_flight = u32::from(scope.queued.is_none());
            let mut snapshot = pool.snapshot(&[("a", 0), ("b", in_flight)]);
            snapshot.ownership.bound = Some(id("a"));
            snapshot.ownership.follow = Some(id("a"));
            snapshot.ownership.pinned = Some(id("b"));
            snapshot
        });
        let mut selection = pin!(schedule(input, adapter));
        assert!(poll!(&mut selection).is_pending());
        assert!(pool.queue.has_waiters(&id("b")));
        assert!(!pool.queue.has_waiters(&id("a")));
        pool.queue.notify_capacity_available(&id("b"));
        assert_eq!(selection.await.unwrap().value, id("b"));
        assert_eq!(*pool.attempts.lock().unwrap(), [id("b")]);
        let calls = scheduler.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        for call in calls.iter() {
            assert_eq!(call.candidates().len(), 1);
            assert_eq!(call.candidates()[0].account_id(), &id("b"));
        }
        assert!(!pool.queue.has_waiters(&id("b")));
    });
}

#[test]
fn a_full_strict_queue_only_allows_one_immediate_reselection_when_permitted() {
    for allow_reselect in [false, true] {
        let mut pool = Pool::new(vec![Acquired(Box::new(()))]);
        pool.policy = pool.policy.with_switch_account_on_queue_failure(true);
        let _ahead = pool
            .queue
            .enqueue(&[id("a")], 1, Instant::now() + Duration::from_secs(5))
            .unwrap();
        let mut input = pool.input();
        input.allow_reselect = allow_reselect;
        let mut reads = 0;
        let adapter = Adapter(|scope: Scope<'_>| {
            reads += 1;
            if reads > 1 {
                assert_eq!(scope.rejection, Some(QueueRejection::Full));
                assert_eq!(scope.queue.max_waiting, 0);
            }
            let mut snapshot = pool.snapshot(&[("a", 0), ("b", 0)]);
            snapshot.ownership.bound = Some(id("a"));
            snapshot.context.preferred_account = Some(id("a"));
            snapshot
        });
        let result = block_on(schedule(input, adapter));
        if allow_reselect {
            assert_eq!(result.unwrap().value, id("b"));
            assert_eq!(reads, 2);
            assert_eq!(*pool.attempts.lock().unwrap(), [id("b")]);
        } else {
            assert!(matches!(
                result,
                Err(ScheduleError::Queue(QueueRejection::Full))
            ));
            assert_eq!(reads, 1);
            assert!(pool.attempts.lock().unwrap().is_empty());
        }
        assert!(pool.queue.has_waiters(&id("a")));
        assert!(!pool.queue.has_waiters(&id("b")));
    }
}

struct ReleaseGate {
    resume: oneshot::Receiver<()>,
    released: oneshot::Sender<()>,
}

impl ProviderLeaseGuard for ReleaseGate {
    fn release(self: Box<Self>) -> BoxFuture<'static, Result<(), ProviderStoreError>> {
        Box::pin(async move {
            self.resume.await.unwrap();
            self.released.send(()).unwrap();
            Ok(())
        })
    }
}

#[test]
fn conflict_leaves_the_queue_and_finishes_release_before_rereading_ownership() {
    block_on(async {
        let (release, resume) = oneshot::channel();
        let (released, mut completed) = oneshot::channel();
        let pool = Pool::new(vec![
            Acquired(Box::new(ReleaseGate { resume, released })),
            Acquired(Box::new(())),
        ]);
        let mut reads = 0;
        let adapter = Adapter(|scope: Scope<'_>| {
            reads += 1;
            match reads {
                1 => pool.snapshot(&[("a", 1)]),
                2 => {
                    assert_eq!(scope.queued, Some(&id("a")));
                    let mut snapshot = pool.snapshot(&[("a", 0)]);
                    snapshot.state = Step::Conflict;
                    snapshot
                }
                3 => {
                    assert_eq!(completed.try_recv().unwrap(), Some(()));
                    assert!(scope.queued.is_none());
                    let mut snapshot = pool.snapshot(&[("a", 0), ("b", 0)]);
                    snapshot.ownership.pinned = Some(id("b"));
                    snapshot
                }
                _ => panic!("提交冲突只需重读一次"),
            }
        });
        let mut selection = pin!(schedule(pool.input(), adapter));
        assert!(poll!(&mut selection).is_pending());
        assert!(pool.queue.has_waiters(&id("a")));
        pool.queue.notify_capacity_available(&id("a"));
        assert!(poll!(&mut selection).is_pending());
        assert!(!pool.queue.has_waiters(&id("a")));
        assert_eq!(*pool.attempts.lock().unwrap(), [id("a")]);
        release.send(()).unwrap();
        assert_eq!(selection.await.unwrap().value, id("b"));
        assert_eq!(*pool.attempts.lock().unwrap(), [id("a"), id("b")]);
    });
}

#[test]
fn cancellation_interrupts_repeated_stale_preparations_without_a_lease() {
    block_on(async {
        let pool = Pool::new(vec![]);
        let mut reads = 0;
        let adapter = Adapter(|_: Scope<'_>| {
            reads += 1;
            assert!(reads <= 2, "连续同步失效时应让取消信号得到轮询");
            let mut snapshot = pool.snapshot(&[("a", 0)]);
            snapshot.state = Step::Stale;
            snapshot
        });
        let mut selection = Box::pin(schedule(pool.input(), adapter));
        assert!(poll!(&mut selection).is_pending());
        assert!(poll!(&mut selection).is_pending());
        pool.cancellation.cancel();
        assert!(matches!(selection.await, Err(ScheduleError::Cancelled)));
        assert_eq!(reads, 2);
        assert!(pool.attempts.lock().unwrap().is_empty());
    });
}

#[test]
fn cancellation_drops_the_lease_while_commit_is_pending() {
    block_on(async {
        let (release, resume) = oneshot::channel();
        let (released, _completed) = oneshot::channel();
        let pool = Pool::new(vec![Acquired(Box::new(ReleaseGate { resume, released }))]);
        let (started, committing) = oneshot::channel();
        let mut started = Some(started);
        let adapter = Adapter(|scope: Scope<'_>| {
            if scope.queued.is_none() {
                return pool.snapshot(&[("a", 1)]);
            }
            let mut snapshot = pool.snapshot(&[("a", 0)]);
            snapshot.state = Step::PendingCommit(started.take().unwrap());
            snapshot
        });
        let mut selection = pin!(schedule(pool.input(), adapter));
        assert!(poll!(&mut selection).is_pending());
        assert!(pool.queue.has_waiters(&id("a")));
        pool.queue.notify_capacity_available(&id("a"));
        assert!(poll!(&mut selection).is_pending());
        assert_eq!(committing.now_or_never(), Some(Ok(())));
        assert!(!pool.queue.has_waiters(&id("a")));
        assert!(!release.is_canceled());
        pool.cancellation.cancel();
        assert!(matches!(selection.await, Err(ScheduleError::Cancelled)));
        assert!(release.is_canceled());
        assert_eq!(*pool.attempts.lock().unwrap(), [id("a")]);
    });
}

#[test]
fn cancelling_a_delayed_wait_releases_its_position_without_repeating_the_policy_call() {
    block_on(async {
        let pool = Pool::new(vec![]);
        let scheduler = Scheduler::new(vec![AccountScheduleDecision::Delegate {
            rules: vec![delay("a", 60_000)],
        }]);
        let policy = scheduler.policy();
        let mut input = pool.input();
        input.request_policy = Some(&policy);
        let adapter = Adapter(|_: Scope<'_>| pool.snapshot(&[("a", 0)]));
        let mut selection = pin!(schedule(input, adapter));
        assert!(poll!(&mut selection).is_pending());
        assert!(pool.queue.has_waiters(&id("a")));
        pool.queue.notify_capacity_available(&id("a"));
        assert!(poll!(&mut selection).is_pending());
        assert_eq!(pool.queue.depths(&[id("a")]).await.unwrap(), [1]);
        pool.cancellation.cancel();
        assert!(matches!(selection.await, Err(ScheduleError::Cancelled)));
        assert_eq!(scheduler.calls.lock().unwrap().len(), 1);
        assert!(pool.attempts.lock().unwrap().is_empty());
        assert!(!pool.queue.has_waiters(&id("a")));
    });
}

#[tokio::test(start_paused = true)]
async fn waiting_on_a_can_admit_b_after_two_delays_without_starting_another_attempt() {
    let pool = Pool::new(vec![Acquired(Box::new(()))]);
    let scheduler = Scheduler::new(vec![
        AccountScheduleDecision::Delegate {
            rules: vec![delay("a", 60_000), delay("b", 250)],
        },
        AccountScheduleDecision::Delegate {
            rules: vec![delay("b", 250)],
        },
        AccountScheduleDecision::Delegate { rules: vec![] },
    ]);
    let policy = scheduler.policy();
    let mut input = pool.input();
    input.request_policy = Some(&policy);
    let adapter = Adapter(|_: Scope<'_>| pool.snapshot(&[("a", 0), ("b", 0)]));
    let mut selection = pin!(schedule(input, adapter));
    for round in 1..=2 {
        assert!(selection.as_mut().now_or_never().is_none());
        assert_eq!(scheduler.calls.lock().unwrap().len(), round);
        assert!(pool.queue.has_waiters(&id("a")));

        // 临近到期的容量通知不能提前放行
        advance(Duration::from_millis(249)).await;
        pool.queue.notify_capacity_available(&id("a"));
        assert!(selection.as_mut().now_or_never().is_none());
        assert_eq!(scheduler.calls.lock().unwrap().len(), round);
        assert!(pool.attempts.lock().unwrap().is_empty());
        assert!(pool.queue.has_waiters(&id("a")));
        if round == 1 {
            advance(Duration::from_millis(1)).await;
        }
    }
    // 第二次由 B 的延迟到期唤醒，等到 A 的下次容量复查会错过 500 毫秒的准入时刻
    let admitted = timeout(Duration::from_millis(2), selection)
        .await
        .expect("B 到期应立即复查")
        .unwrap();
    assert_eq!(admitted.elapsed, Duration::from_millis(500));
    assert_eq!(admitted.value, id("b"));
    assert_eq!(*pool.attempts.lock().unwrap(), [id("b")]);
    let calls = scheduler.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(
        calls
            .iter()
            .all(|call| call.attempt_index() == NonZeroU32::MIN)
    );
    assert!(!pool.queue.has_waiters(&id("a")));
}

#[tokio::test(start_paused = true)]
async fn a_delay_consumes_the_original_wait_budget_even_for_a_new_selection() {
    // 同时到期也应先结束排队，不能多发一次调度请求
    for delay_ms in [20, 60_000] {
        let pool = Pool::new(vec![]);
        let scheduler = Scheduler::new(vec![AccountScheduleDecision::Delegate {
            rules: vec![delay("a", delay_ms)],
        }]);
        let policy = scheduler.policy();
        let mut input = pool.input();
        input.request_policy = Some(&policy);
        input.queue_policy.timeout = Duration::from_millis(20);
        let adapter = Adapter(|_: Scope<'_>| pool.snapshot(&[("a", 0)]));
        let mut selection = pin!(schedule(input, adapter));
        assert!(selection.as_mut().now_or_never().is_none());
        advance(Duration::from_millis(19)).await;
        assert!(selection.as_mut().now_or_never().is_none());
        assert!(pool.queue.has_waiters(&id("a")));
        let before = tokio::time::Instant::now();
        assert!(matches!(
            timeout(Duration::from_millis(2), selection).await,
            Ok(Err(ScheduleError::Queue(QueueRejection::Timeout)))
        ));
        assert_eq!(before.elapsed(), Duration::from_millis(1));
        assert_eq!(scheduler.calls.lock().unwrap().len(), 1);
        assert!(!pool.queue.has_waiters(&id("a")));

        let adapter = Adapter(|_: Scope<'_>| pool.snapshot(&[("b", 1)]));
        let retry = schedule(pool.input(), adapter).now_or_never();
        assert!(matches!(
            retry,
            Some(Err(ScheduleError::Queue(QueueRejection::Timeout)))
        ));
        assert!(!pool.queue.has_waiters(&id("b")));
        assert!(pool.attempts.lock().unwrap().is_empty());
    }
}
