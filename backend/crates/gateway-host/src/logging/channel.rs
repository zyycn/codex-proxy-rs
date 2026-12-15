//! 单个文件通道的队列额度、拒收分类和原始分片耗时

use std::fs::File;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use gateway_admin::model::system::{FileLogMetrics, LogQueueMetrics, LogTiming};

const ERROR_CAPACITY: usize = 512;
const ERROR_BYTES: usize = 8 * 1024 * 1024;

// 通道不另设容量；预留在复制正文之前完成，并随记录释放，包含正在写入的记录
struct Budget {
    items: AtomicUsize,
    bytes: AtomicUsize,
    peak_items: AtomicUsize,
    peak_bytes: AtomicUsize,
    maximum_items: usize,
    maximum_bytes: usize,
}

impl Budget {
    fn new(maximum_items: usize, maximum_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            items: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            peak_items: AtomicUsize::new(0),
            peak_bytes: AtomicUsize::new(0),
            maximum_items,
            maximum_bytes,
        })
    }

    fn snapshot(&self) -> LogQueueMetrics {
        LogQueueMetrics {
            items: self.items.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            peak_items: self.peak_items.load(Ordering::Relaxed),
            peak_bytes: self.peak_bytes.load(Ordering::Relaxed),
            limit_items: self.maximum_items,
            limit_bytes: self.maximum_bytes,
        }
    }

    fn reserve(self: &Arc<Self>, bytes: usize) -> Result<Reservation, Rejection> {
        let items = self
            .items
            .try_update(Ordering::AcqRel, Ordering::Acquire, |items| {
                items
                    .checked_add(1)
                    .filter(|items| *items <= self.maximum_items)
            })
            .map_err(|_| Rejection::Items)?;
        let Ok(used) = self
            .bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes)
                    .filter(|used| *used <= self.maximum_bytes)
            })
        else {
            self.items.fetch_sub(1, Ordering::AcqRel);
            return Err(Rejection::Bytes);
        };
        if items + 1 > self.peak_items.load(Ordering::Relaxed) {
            self.peak_items.fetch_max(items + 1, Ordering::Relaxed);
        }
        if used + bytes > self.peak_bytes.load(Ordering::Relaxed) {
            self.peak_bytes.fetch_max(used + bytes, Ordering::Relaxed);
        }
        Ok(Reservation {
            budget: Arc::clone(self),
            bytes,
        })
    }
}

pub(super) struct Reservation {
    budget: Arc<Budget>,
    bytes: usize,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget.bytes.fetch_sub(self.bytes, Ordering::AcqRel);
        self.budget.items.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) enum Rejection {
    Items,
    Bytes,
    Closed,
}

#[derive(Default)]
struct Timing {
    count: AtomicU64,
    last: AtomicU64,
    max: AtomicU64,
}

impl Timing {
    fn record(&self, elapsed: Duration) {
        let micros = elapsed.as_micros() as u64;
        self.last.store(micros, Ordering::Relaxed);
        self.max.fetch_max(micros, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> LogTiming {
        LogTiming {
            count: self.count.load(Ordering::Relaxed),
            last_micros: self.last.load(Ordering::Relaxed),
            max_micros: self.max.load(Ordering::Relaxed),
        }
    }
}

pub(super) struct FileChannel {
    name: &'static str,
    regular: Arc<Budget>,
    reserve: Arc<Budget>,
    rejected_items: AtomicU64,
    rejected_bytes: AtomicU64,
    rejected_closed: AtomicU64,
    rotation: Timing,
    sync: Timing,
    sync_failures: AtomicU64,
}

impl FileChannel {
    pub(super) fn new(prefix: &'static str, items: usize, bytes: usize) -> Self {
        Self {
            name: prefix.trim_start_matches("codex-proxy-rs-"),
            regular: Budget::new(items, bytes),
            reserve: Budget::new(ERROR_CAPACITY, ERROR_BYTES),
            rejected_items: AtomicU64::new(0),
            rejected_bytes: AtomicU64::new(0),
            rejected_closed: AtomicU64::new(0),
            rotation: Timing::default(),
            sync: Timing::default(),
            sync_failures: AtomicU64::new(0),
        }
    }

    pub(super) fn reserve(&self, bytes: usize, important: bool) -> Result<Reservation, Rejection> {
        match self.regular.reserve(bytes) {
            Err(_) if important => self.reserve.reserve(bytes),
            result => result,
        }
    }

    pub(super) fn rejected(&self, reason: Rejection) {
        let count = match reason {
            Rejection::Items => &self.rejected_items,
            Rejection::Bytes => &self.rejected_bytes,
            Rejection::Closed => &self.rejected_closed,
        };
        count.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn rotated(&self, elapsed: Duration) {
        self.rotation.record(elapsed);
    }

    pub(super) fn sync(&self, file: &File) -> io::Result<()> {
        let start = Instant::now();
        let result = file.sync_all();
        self.sync.record(start.elapsed());
        if result.is_err() {
            self.sync_failures.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    pub(super) fn snapshot(&self) -> FileLogMetrics {
        FileLogMetrics {
            channel: self.name,
            regular: self.regular.snapshot(),
            reserve: self.reserve.snapshot(),
            rejected_items: self.rejected_items.load(Ordering::Relaxed),
            rejected_bytes: self.rejected_bytes.load(Ordering::Relaxed),
            rejected_closed: self.rejected_closed.load(Ordering::Relaxed),
            rotation: self.rotation.snapshot(),
            sync: self.sync.snapshot(),
            sync_failures: self.sync_failures.load(Ordering::Relaxed),
        }
    }
}
