//! 随请求存活的有界等待位置；执行容量仍由原子准入/租约端口裁决

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::task::Poll;
use std::time::{Duration, Instant, SystemTime};

use futures::future::BoxFuture;
use futures::{FutureExt, future::poll_fn, pin_mut, select_biased, task::AtomicWaker};
use futures_timer::Delay;

use std::num::NonZeroU64;

/// 每类准入等待的上限，存储预检同样不能在队列前无限积压
pub const MAX_TOTAL_WAITING: usize = 1_024;
const CAPACITY_RECHECK_INTERVAL: Duration = Duration::from_millis(100);
const NON_HEAD_RECHECK_INTERVAL: Duration = Duration::from_millis(500);

/// 账号延迟、队位复查和超时共用同一单调时钟
pub(crate) fn wait_now() -> Instant {
    tokio::time::Instant::now().into_std()
}

#[derive(Clone, Copy)]
struct WaitDeadline(Instant);

impl WaitDeadline {
    fn remaining(self) -> Result<Duration, QueueRejection> {
        self.0
            .checked_duration_since(wait_now())
            .filter(|duration| !duration.is_zero())
            .ok_or(QueueRejection::Timeout)
    }

    fn recheck(self, interval: Duration, by: Option<Instant>) -> impl Future<Output = ()> {
        let next = (wait_now() + interval).min(self.0);
        Self(by.map_or(next, |at| next.min(at))).wait()
    }

    // 网关使用运行时的时钟和唤醒器，独立执行器没有 Tokio 时间驱动
    async fn wait(self) {
        let Ok(remaining) = self.remaining() else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::time::sleep_until(self.0.into()).await;
        } else {
            Delay::new(remaining).await;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConcurrencyQueuePolicy {
    pub max_waiting: u32,
    pub timeout: Duration,
}

/// 等待层只感知排空信号，信号来源由执行层适配
pub(crate) trait WaitCancellation: Send + Sync + std::fmt::Debug {
    fn wait_cancelled(&self) -> BoxFuture<'_, ()>;
}

/// 从首次入队开始计时，同一层的重新排队与重试共享截止时刻
#[derive(Debug, Clone, Default)]
pub struct ConcurrencyWaitBudget {
    deadline: Arc<OnceLock<Instant>>,
    draining: Option<Arc<dyn WaitCancellation>>,
    revision: Option<NonZeroU64>,
}

impl ConcurrencyWaitBudget {
    pub(crate) fn new(draining: Option<impl WaitCancellation + 'static>, revision: u64) -> Self {
        Self {
            draining: draining.map(|signal| Arc::new(signal) as Arc<dyn WaitCancellation>),
            revision: NonZeroU64::new(revision),
            ..Self::default()
        }
    }

    fn deadline(&self, timeout: Duration, request_deadline: Option<SystemTime>) -> WaitDeadline {
        let now = wait_now();
        let remaining = request_deadline.map_or(timeout, |at| {
            at.duration_since(SystemTime::now()).unwrap_or_default()
        });
        let deadline = *self.deadline.get_or_init(|| now + timeout);
        WaitDeadline(deadline.min(now + remaining))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum QueueRejection {
    #[error("concurrency wait queue is full")]
    Full,
    #[error("concurrency wait deadline elapsed")]
    Timeout,
    #[error("concurrency wait queue unavailable")]
    Unavailable,
}

/// 同一队列内的等待类别：高优先级排在已有高优先级等待者之后、全部普通等待者之前
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WaitPriority {
    #[default]
    Normal,
    High,
}

/// 队位资格仅供选号，实际申请运行名额时必须携带同一队位再次原子核对
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct QueueClaim {
    pub token: Option<String>,
    pub priority: WaitPriority,
    pub revision: Option<NonZeroU64>,
}

/// 共享队位由当前请求独占，取消或换队时 Drop 按令牌退队
pub trait SharedWaitTicket: Send + Sync {
    fn token(&self) -> &str;
    fn acquired(&mut self);
    fn notified(&self) -> BoxFuture<'_, ()>;
    fn refresh(&self, remaining: Duration) -> BoxFuture<'_, Result<bool, QueueRejection>>;
}

pub trait SharedWaitQueue<K>: Send + Sync {
    fn depths<'a>(&'a self, keys: &'a [K]) -> BoxFuture<'a, Result<Vec<usize>, QueueRejection>>;
    /// 单个候选满时可换队，同一容量池的总队位耗尽则直接拒绝为 QueueRejection::Full
    fn enqueue<'a>(
        &'a self,
        key: &'a K,
        priority: WaitPriority,
        revision: Option<NonZeroU64>,
        max_waiting: u32,
        max_total: usize,
        remaining: Duration,
    ) -> BoxFuture<'a, Result<SharedEnqueue<K>, QueueRejection>>;
}

pub enum SharedEnqueue<K> {
    Joined(SharedPosition<K>),
    KeyFull,
}

/// 入队时一并返回重试资格，多个名额同时释放时可有多个合格队位
pub struct SharedPosition<K> {
    pub key: K,
    pub ticket: Box<dyn SharedWaitTicket>,
    pub eligible: bool,
}

struct Waiter {
    waker: AtomicWaker,
    capacity_changed: AtomicBool,
    priority: WaitPriority,
}

impl Waiter {
    fn notify_capacity_available(&self) {
        self.capacity_changed.store(true, Ordering::Release);
        self.waker.wake();
    }
}

struct QueueState<K> {
    queues: HashMap<K, VecDeque<Arc<Waiter>>>,
    total: usize,
    releases: u64,
}

type LocalQueue<K> = Mutex<QueueState<K>>;

fn record_release<K: Eq + Hash>(state: &LocalQueue<K>, key: &K) -> Option<Arc<Waiter>> {
    let mut state = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.releases = state.releases.wrapping_add(1);
    state.queues.get(key).and_then(VecDeque::front).cloned()
}

/// 同一容量池的选择器共享释放通知，各自保留独立的队位和等待上限
pub struct LocalCapacityNotifications<K> {
    queues: Mutex<Vec<Weak<LocalQueue<K>>>>,
}

impl<K> Default for LocalCapacityNotifications<K> {
    fn default() -> Self {
        Self {
            queues: Mutex::default(),
        }
    }
}

fn add_local_depths<K: Eq + Hash>(queue: &LocalQueue<K>, keys: &[K], counts: &mut [usize]) {
    let state = queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (key, count) in keys.iter().zip(counts) {
        *count += state.queues.get(key).map_or(0, VecDeque::len);
    }
}

impl<K: Eq + Hash> LocalCapacityNotifications<K> {
    /// 单机各选择器持有独立队列，按有效订阅汇总，不参与唤醒或取得队位
    #[must_use]
    pub fn depths(&self, keys: &[K]) -> Vec<usize> {
        let queues = self
            .queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        let mut counts = vec![0; keys.len()];
        for queue in queues {
            add_local_depths(&queue, keys, &mut counts);
        }
        counts
    }

    #[must_use]
    pub fn subscribe(&self) -> ConcurrencyWaitQueue<K> {
        let queue = ConcurrencyWaitQueue::default();
        let mut queues = self
            .queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queues.retain(|state| state.strong_count() > 0);
        queues.push(Arc::downgrade(&queue.state));
        queue
    }

    pub fn notify_capacity_available(&self, key: &K) {
        // 不持锁执行唤醒，且不延长已卸载选择器的生命周期
        let heads = self
            .queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(Weak::upgrade)
            .filter_map(|queue| record_release(&queue, key))
            .collect::<Vec<_>>();
        for head in heads {
            head.notify_capacity_available();
        }
    }
}

/// 只保存等待者与唤醒器，既不持有请求正文，也不复制运行中并发计数
#[derive(Clone)]
pub struct ConcurrencyWaitQueue<K> {
    state: Arc<LocalQueue<K>>,
    shared: Option<Arc<dyn SharedWaitQueue<K>>>,
}

impl<K> Default for ConcurrencyWaitQueue<K> {
    fn default() -> Self {
        Self {
            shared: None,
            state: Arc::new(Mutex::new(QueueState {
                queues: HashMap::new(),
                total: 0,
                releases: 0,
            })),
        }
    }
}

impl<K: Clone + Eq + Hash> ConcurrencyWaitQueue<K> {
    /// 按输入顺序读取仍占用队位的请求数
    pub async fn depths(&self, keys: &[K]) -> Result<Vec<usize>, QueueRejection> {
        if let Some(shared) = &self.shared {
            return shared.depths(keys).await;
        }
        let mut counts = vec![0; keys.len()];
        add_local_depths(&self.state, keys, &mut counts);
        Ok(counts)
    }

    #[must_use]
    pub fn shared(port: Arc<dyn SharedWaitQueue<K>>) -> Self {
        Self {
            shared: Some(port),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn is_shared(&self) -> bool {
        self.shared.is_some()
    }

    /// 仅通知当前队首重查容量，实际名额仍由准入端口裁决
    pub fn notify_capacity_available(&self, key: &K) {
        if let Some(head) = record_release(&self.state, key) {
            head.notify_capacity_available();
        }
    }

    #[must_use]
    pub fn has_waiters(&self, key: &K) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .queues
            .get(key)
            .is_some_and(|queue| !queue.is_empty())
    }

    fn releases(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .releases
    }

    /// 是否存在排在该类别请求之前的等待者；普通请求让位于全部等待者，高优先级只让位于同类
    fn has_waiters_ahead_of(&self, key: &K, priority: WaitPriority) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .queues
            .get(key)
            .and_then(VecDeque::front)
            .is_some_and(|head| priority == WaitPriority::Normal || head.priority == priority)
    }

    pub fn enqueue(
        &self,
        keys: &[K],
        max_waiting: u32,
        deadline: Instant,
    ) -> Result<WaitTicket<K>, QueueRejection> {
        self.enqueue_with_priority(keys, max_waiting, deadline, |_, waiting| -(waiting as f64))
    }

    /// 在同一锁内读取队长并入队，分数越大越优先，同分沿用候选顺序
    /// 回调只做内存评分，不得阻塞或再次访问本队列
    pub fn enqueue_with_priority(
        &self,
        keys: &[K],
        max_waiting: u32,
        deadline: Instant,
        priority: impl FnMut(&K, usize) -> f64,
    ) -> Result<WaitTicket<K>, QueueRejection> {
        self.enqueue_ranked(
            keys,
            max_waiting,
            WaitDeadline(deadline),
            WaitPriority::Normal,
            None,
            priority,
        )
    }

    /// 高优先级等待者不受单队列 `max_waiting` 限制，但仍要求排队已开启并受全局容量约束
    fn enqueue_ranked(
        &self,
        keys: &[K],
        max_waiting: u32,
        deadline: WaitDeadline,
        waiter_priority: WaitPriority,
        observed_releases: Option<u64>,
        mut priority: impl FnMut(&K, usize) -> f64,
    ) -> Result<WaitTicket<K>, QueueRejection> {
        deadline.remaining()?;
        // 同步接口只支持本地队列，共享队列须经 CapacityWait 在存储端取得队位
        if self.is_shared() {
            return Err(QueueRejection::Unavailable);
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.total >= MAX_TOTAL_WAITING {
            return Err(QueueRejection::Full);
        }
        let key = keys
            .iter()
            .filter_map(|key| {
                let len = state.queues.get(key).map_or(0, VecDeque::len);
                let admitted = max_waiting > 0
                    && (waiter_priority == WaitPriority::High || len < max_waiting as usize);
                admitted.then(|| (key, priority(key, len)))
            })
            .min_by(|(_, left), (_, right)| right.total_cmp(left))
            .map(|(key, _)| key.clone())
            .ok_or(QueueRejection::Full)?;
        // 容量读取与入队之间可能已释放名额，池内其他账号释放至多多触发一次复核
        let changed = observed_releases.is_some_and(|seen| seen != state.releases);
        let queue = state.queues.entry(key.clone()).or_default();
        let position = match waiter_priority {
            WaitPriority::Normal => queue.len(),
            WaitPriority::High => {
                queue.partition_point(|waiter| waiter.priority == WaitPriority::High)
            }
        };
        let waiter = Arc::new(Waiter {
            waker: AtomicWaker::new(),
            capacity_changed: AtomicBool::new(position == 0 && changed),
            priority: waiter_priority,
        });
        // 插到队首时原队首失去位置，它的有界重查会自然让出；新队首随后自行轮询到位
        queue.insert(position, Arc::clone(&waiter));
        state.total += 1;
        Ok(WaitTicket {
            state: Arc::clone(&self.state),
            key,
            waiter,
            deadline,
            departed: false,
        })
    }
}

/// Drop 同步回收等待位置，包括尚未轮到队首的取消请求
pub struct WaitTicket<K: Eq + Hash> {
    state: Arc<LocalQueue<K>>,
    key: K,
    waiter: Arc<Waiter>,
    deadline: WaitDeadline,
    departed: bool,
}

impl<K: Eq + Hash> WaitTicket<K> {
    #[must_use]
    pub const fn key(&self) -> &K {
        &self.key
    }

    fn is_head(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .queues
            .get(&self.key)
            .and_then(VecDeque::front)
            .is_some_and(|head| Arc::ptr_eq(head, &self.waiter))
    }

    pub async fn turn(&self) -> Result<(), QueueRejection> {
        let ready = poll_fn(|cx| {
            self.waiter.waker.register(cx.waker());
            if self.is_head() {
                // 晋升本身已经触发本轮复核，不能把同一通知留给下一次重试
                self.waiter.capacity_changed.store(false, Ordering::Relaxed);
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .fuse();
        let timeout = self.deadline.wait().fuse();
        pin_mut!(ready, timeout);
        select_biased! {
            _ = timeout => Err(QueueRejection::Timeout),
            () = ready => self.deadline.remaining().map(|_| ()),
        }
    }

    async fn wait_for_capacity_change(&self, by: Option<Instant>) {
        // 先注册再消费信号，保留重查期间的释放通知，合并同一轮的多次释放
        let changed = poll_fn(|cx| {
            self.waiter.waker.register(cx.waker());
            if self.waiter.capacity_changed.swap(false, Ordering::Acquire) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .fuse();
        // 未收到通知或租约自然到期时仍按原周期重查
        let recheck = self.deadline.recheck(CAPACITY_RECHECK_INTERVAL, by).fuse();
        pin_mut!(changed, recheck);
        select_biased! {
            () = changed => (),
            () = recheck => (),
        }
    }

    pub async fn retry(&self) -> Result<(), QueueRejection> {
        self.retry_or_recheck(false, None).await
    }

    async fn retry_or_recheck(
        &self,
        periodic: bool,
        by: Option<Instant>,
    ) -> Result<(), QueueRejection> {
        if !self.is_head() {
            if !periodic {
                return self.turn().await;
            }
            // 非队首由位置释放唤醒，低频重查覆盖外部调度状态变化
            let turn = self.turn().fuse();
            let recheck = self.deadline.recheck(NON_HEAD_RECHECK_INTERVAL, by).fuse();
            pin_mut!(turn, recheck);
            return select_biased! {
                result = turn => result,
                () = recheck => self.deadline.remaining().map(|_| ()),
            };
        }
        self.wait_for_capacity_change(by).await;
        if !periodic {
            return self.turn().await;
        }
        self.deadline.remaining().map(|_| ())
    }
}

impl<K: Eq + Hash> WaitTicket<K> {
    // 换队时显式退出，返回是否由自己释放了旧队首
    fn leave(&mut self) -> bool {
        if std::mem::replace(&mut self.departed, true) {
            return false;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(queue) = state.queues.get_mut(&self.key) else {
            return false;
        };
        let Some(index) = queue
            .iter()
            .position(|item| Arc::ptr_eq(item, &self.waiter))
        else {
            return false;
        };
        queue.remove(index);
        let next = queue.front().cloned();
        if queue.is_empty() {
            state.queues.remove(&self.key);
        }
        state.total -= 1;
        if index == 0 {
            // 退出可能早于后继入队，也可能处于入队到首次轮询之间
            state.releases = state.releases.wrapping_add(1);
            if let Some(next) = next {
                next.capacity_changed.store(true, Ordering::Release);
                drop(state);
                next.waker.wake();
            }
        }
        index == 0
    }
}

impl<K: Eq + Hash> Drop for WaitTicket<K> {
    fn drop(&mut self) {
        self.leave();
    }
}

/// 单层等待位置与观测；时间预算由请求共享，重选账号不会重新开始计时
pub struct CapacityWait<'a, K: Eq + Hash> {
    queue: &'a ConcurrencyWaitQueue<K>,
    policy: ConcurrencyQueuePolicy,
    request_deadline: Option<SystemTime>,
    budget: &'a ConcurrencyWaitBudget,
    priority: WaitPriority,
    periodic_recheck: bool,
    recheck_at: Option<Instant>,
    started_at: Option<Instant>,
    observed_releases: Option<u64>,
    ticket: Option<WaitTicket<K>>,
    position: Option<SharedPosition<K>>,
}

impl<'a, K: Clone + Eq + Hash> CapacityWait<'a, K> {
    #[must_use]
    pub fn new(
        queue: &'a ConcurrencyWaitQueue<K>,
        policy: ConcurrencyQueuePolicy,
        request_deadline: impl Into<Option<SystemTime>>,
        budget: &'a ConcurrencyWaitBudget,
    ) -> Self {
        Self {
            queue,
            policy,
            request_deadline: request_deadline.into(),
            budget,
            priority: WaitPriority::Normal,
            periodic_recheck: false,
            recheck_at: None,
            started_at: None,
            observed_releases: (!queue.is_shared() && policy.max_waiting > 0)
                .then(|| queue.releases()),
            ticket: None,
            position: None,
        }
    }

    #[must_use]
    pub const fn with_priority(mut self, priority: WaitPriority) -> Self {
        self.priority = priority;
        self
    }

    /// 允许非队首低频复核外部调度状态，当前队列准入仍由 can_try 裁决
    #[must_use]
    pub const fn with_periodic_recheck(mut self, enabled: bool) -> Self {
        self.periodic_recheck = enabled;
        self
    }

    /// 只提前下一轮容量复查，不改变等待预算、队位和租约准入
    pub fn recheck_by(&mut self, at: Option<Instant>) {
        self.recheck_at = at;
    }

    /// 当前等待位置，供调用方按请求归属限定重查范围
    #[must_use]
    pub fn queued_key(&self) -> Option<&K> {
        self.ticket
            .as_ref()
            .map(WaitTicket::key)
            .or_else(|| self.position.as_ref().map(|position| &position.key))
    }

    #[must_use]
    pub fn claim(&self, key: &K) -> QueueClaim {
        QueueClaim {
            token: self
                .position
                .as_ref()
                .filter(|position| &position.key == key)
                .map(|position| position.ticket.token().to_owned()),
            priority: self.priority,
            revision: self.budget.revision,
        }
    }

    /// 准入后立即退出原队位。共享队位由存储端原子交接，绑定冲突后重选沿用原预算
    pub fn acquired(&mut self, key: &K) {
        if let Some(mut ticket) = self.ticket.take()
            && ticket.leave()
        {
            self.observed_releases = self.observed_releases.map(|seen| seen.wrapping_add(1));
        }
        if let Some(mut position) = self.position.take()
            && &position.key == key
        {
            position.ticket.acquired();
        }
    }

    #[must_use]
    /// 候选筛选时可跳过空队列的逐项查询，实际准入前仍需用 can_try 复核
    pub fn may_block(&self) -> bool {
        if self.queue.is_shared() {
            return self
                .position
                .as_ref()
                .is_some_and(|position| !position.eligible);
        }
        self.queue
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .total
            > 0
    }

    #[must_use]
    pub fn can_try(&self, key: &K) -> bool {
        if self.queue.is_shared() {
            return self
                .position
                .as_ref()
                .is_none_or(|position| &position.key != key || position.eligible);
        }
        if let Some(ticket) = self.ticket.as_ref().filter(|ticket| ticket.key() == key) {
            // 重读容量期间可能被高优先级请求插队，持有 ticket 不代表仍有选号资格
            ticket.is_head()
        } else {
            !self.queue.has_waiters_ahead_of(key, self.priority)
        }
    }

    #[must_use]
    pub fn elapsed(&self) -> Duration {
        self.started_at.map_or(Duration::ZERO, |start| {
            wait_now().saturating_duration_since(start)
        })
    }

    pub async fn wait(&mut self, keys: &[K]) -> Result<(), QueueRejection> {
        self.wait_with_priority(keys, |_, waiting| -(waiting as f64))
            .await
    }

    /// 只在首次入队或原账号不再合格时重新选队列，已取得的位置不因评分变化而移动
    pub async fn wait_with_priority(
        &mut self,
        keys: &[K],
        priority: impl FnMut(&K, usize) -> f64,
    ) -> Result<(), QueueRejection> {
        // 只退出排队，已发送的尝试继续续租和消费响应
        if let Some(draining) = &self.budget.draining {
            let wait = self.wait_for_capacity(keys, priority).fuse();
            pin_mut!(wait);
            return select_biased! {
                () = draining.wait_cancelled().fuse() => Err(QueueRejection::Unavailable),
                result = wait => result,
            };
        }
        self.wait_for_capacity(keys, priority).await
    }

    async fn wait_for_capacity(
        &mut self,
        keys: &[K],
        priority: impl FnMut(&K, usize) -> f64,
    ) -> Result<(), QueueRejection> {
        self.started_at.get_or_insert_with(wait_now);
        let recheck_at = self.recheck_at.take();
        let deadline = self
            .budget
            .deadline(self.policy.timeout, self.request_deadline);
        if let Some(queue) = &self.queue.shared {
            let remote = self
                .wait_shared(queue.as_ref(), keys, deadline, priority, recheck_at)
                .fuse();
            let timeout = deadline.wait().fuse();
            pin_mut!(remote, timeout);
            return select_biased! {
                () = timeout => Err(QueueRejection::Timeout),
                result = remote => result,
            };
        }
        if let Some(mut ticket) = self.ticket.take_if(|ticket| !keys.contains(ticket.key()))
            && ticket.leave()
        {
            // 只补偿复核期间其他请求释放的容量，自己的退队不能触发下一轮立即复核
            self.observed_releases = self.observed_releases.map(|seen| seen.wrapping_add(1));
        }
        if self.ticket.is_none() {
            self.ticket = Some(self.queue.enqueue_ranked(
                keys,
                self.policy.max_waiting,
                deadline,
                self.priority,
                self.observed_releases,
                priority,
            )?);
        }
        if let Some(ticket) = &self.ticket {
            ticket
                .retry_or_recheck(self.periodic_recheck, recheck_at)
                .await?;
            self.observed_releases = Some(self.queue.releases());
        }
        Ok(())
    }

    async fn wait_shared(
        &mut self,
        queue: &dyn SharedWaitQueue<K>,
        keys: &[K],
        deadline: WaitDeadline,
        mut score: impl FnMut(&K, usize) -> f64,
        recheck_at: Option<Instant>,
    ) -> Result<(), QueueRejection> {
        if self
            .position
            .as_ref()
            .is_some_and(|p| !keys.contains(&p.key))
        {
            self.position = None;
        }
        if self.position.is_none() {
            deadline.remaining()?;
            if self.policy.max_waiting == 0 {
                return Err(QueueRejection::Full);
            }
            let depths = if keys.len() > 1 {
                queue.depths(keys).await?
            } else {
                vec![0]
            };
            let mut candidates = keys
                .iter()
                .zip(depths)
                .map(|(key, depth)| (key, score(key, depth)))
                .collect::<Vec<_>>();
            // 只有单个候选满时才按原评分尝试下一候选
            candidates.sort_by(|(_, left), (_, right)| right.total_cmp(left));
            for (key, _) in candidates {
                let SharedEnqueue::Joined(position) = queue
                    .enqueue(
                        key,
                        self.priority,
                        self.budget.revision,
                        self.policy.max_waiting,
                        MAX_TOTAL_WAITING,
                        deadline.remaining()?,
                    )
                    .await?
                else {
                    continue;
                };
                let eligible = position.eligible;
                self.position = Some(position);
                if eligible {
                    deadline.remaining()?;
                    return Ok(());
                }
                break;
            }
        }
        let position = self.position.as_mut().ok_or(QueueRejection::Full)?;
        loop {
            let interval = if position.eligible {
                CAPACITY_RECHECK_INTERVAL
            } else {
                NON_HEAD_RECHECK_INTERVAL
            };
            let by = if position.eligible || self.periodic_recheck {
                recheck_at
            } else {
                None
            };
            select_biased! {
                () = position.ticket.notified().fuse() => (),
                () = deadline.recheck(interval, by).fuse() => (),
            }
            position.eligible = position.ticket.refresh(deadline.remaining()?).await?;
            deadline.remaining()?;
            if position.eligible || self.periodic_recheck {
                return Ok(());
            }
        }
    }
}

impl QueueRejection {
    #[must_use]
    pub const fn provider_kind(self) -> crate::error::ProviderErrorKind {
        match self {
            Self::Full => crate::error::ProviderErrorKind::ConcurrencyQueueFull,
            Self::Timeout => crate::error::ProviderErrorKind::ConcurrencyQueueTimeout,
            Self::Unavailable => crate::error::ProviderErrorKind::ProviderInfrastructureUnavailable,
        }
    }
    #[must_use]
    pub fn gateway_error(self) -> crate::error::GatewayError {
        match self {
            Self::Full => crate::error::GatewayError::concurrency_queue_full(),
            Self::Timeout => crate::error::GatewayError::concurrency_queue_timeout(),
            Self::Unavailable => crate::error::GatewayError::new(
                crate::error::GatewayErrorKind::ProviderInfrastructureUnavailable,
                "The concurrency queue is temporarily unavailable.",
            ),
        }
    }
}
