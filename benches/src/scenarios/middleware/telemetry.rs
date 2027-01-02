//! 统计 SDK 双向管道实际传输和处理器生命周期，按会话分文件保留热更新前的读数

use std::{
    fs, io,
    path::Path,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    task::{Context, Poll},
};

use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[derive(Default)]
struct Totals {
    allocations: AtomicU64,
    allocated_bytes: AtomicU64,
    received: AtomicU64,
    sent: AtomicU64,
    calls: AtomicU64,
    completed: AtomicU64,
    cancelled: AtomicU64,
}

#[derive(Clone, Default)]
pub(super) struct Counters(Arc<Totals>);

impl Counters {
    pub(super) fn enter(&self) -> Guard {
        self.0.calls.fetch_add(1, Relaxed);
        Guard(Some(self.clone()))
    }

    pub(super) fn save(&self, file: &Path) -> io::Result<()> {
        let data = json!({
            "allocations":self.0.allocations.load(Relaxed),
            "allocated_bytes":self.0.allocated_bytes.load(Relaxed),
            "received":self.0.received.load(Relaxed),"sent":self.0.sent.load(Relaxed),
            "calls":self.0.calls.load(Relaxed),"completed":self.0.completed.load(Relaxed),
            "cancelled":self.0.cancelled.load(Relaxed)
        });
        let temp = file.with_extension("tmp");
        fs::write(&temp, data.to_string())?;
        fs::rename(temp, file)
    }
}

pub(super) struct Guard(Option<Counters>);

impl Guard {
    // 只在处理器被轮询时累计当前线程的分配，不将异步挂起期的其他请求计入
    pub(super) async fn run<T>(mut self, task: impl Future<Output = T>) -> T {
        tokio::pin!(task);
        let response = std::future::poll_fn(|cx| {
            let mut result = Poll::Pending;
            let sample = allocation_counter::measure(|| {
                result = task.as_mut().poll(cx);
            });
            if let Some(counters) = &self.0 {
                counters
                    .0
                    .allocations
                    .fetch_add(sample.count_total, Relaxed);
                counters
                    .0
                    .allocated_bytes
                    .fetch_add(sample.bytes_total, Relaxed);
            }
            result
        })
        .await;
        if let Some(counters) = self.0.take() {
            counters.0.completed.fetch_add(1, Relaxed);
        }
        response
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(counters) = &self.0 {
            counters.0.cancelled.fetch_add(1, Relaxed);
        }
    }
}

pub(super) struct Meter<T>(pub(super) T, pub(super) Counters);

impl<T: AsyncRead + Unpin> AsyncRead for Meter<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.0).poll_read(cx, buf);
        self.1
            .0
            .received
            .fetch_add((buf.filled().len() - before) as u64, Relaxed);
        result
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Meter<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.0).poll_write(cx, bytes);
        if let Poll::Ready(Ok(n)) = result {
            self.1.0.sent.fetch_add(n as u64, Relaxed);
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}
