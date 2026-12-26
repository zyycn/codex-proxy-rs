//! 准入存储操作耗时，仅记录固定操作名和结果，不采集请求参数

use std::time::Instant;

pub(crate) async fn observe<T, E>(
    operation: &'static str,
    work: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return work.await;
    }
    let mut timing = Timing {
        operation,
        started: Instant::now(),
        outcome: "cancelled",
    };
    let result = work.await;
    timing.outcome = if result.is_ok() { "ok" } else { "error" };
    result
}

// 外层超时或客户端断开时，尚未完成的存储等待同样可见
struct Timing {
    operation: &'static str,
    started: Instant,
    outcome: &'static str,
}

impl Drop for Timing {
    fn drop(&mut self) {
        tracing::debug!(
            operation = self.operation,
            outcome = self.outcome,
            elapsed_us = self.started.elapsed().as_micros(),
            "准入存储操作耗时"
        );
    }
}
