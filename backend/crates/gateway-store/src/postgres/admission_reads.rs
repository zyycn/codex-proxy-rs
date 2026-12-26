//! 准入阶段每类 PostgreSQL 读取的积压上限和超时恢复

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use gateway_core::concurrency::MAX_TOTAL_WAITING;
use tokio::sync::Semaphore;

#[derive(Debug, thiserror::Error)]
pub(super) enum ReadError {
    #[error("PostgreSQL admission read capacity exhausted")]
    Busy,
    #[error("PostgreSQL admission read timed out")]
    Timeout(#[source] tokio::time::error::Elapsed),
}

/// 各类查询独立恢复，不能因新请求积压阻止已有请求续租、结算或释放
pub(super) struct AdmissionReads {
    slots: Semaphore,
    recovering: AtomicBool,
}

impl Default for AdmissionReads {
    fn default() -> Self {
        Self {
            slots: Semaphore::new(MAX_TOTAL_WAITING),
            recovering: AtomicBool::new(false),
        }
    }
}

impl AdmissionReads {
    pub(super) async fn run<T>(
        &self,
        timeout: Duration,
        work: impl Future<Output = T>,
    ) -> Result<T, ReadError> {
        // 超时后等同类在途操作退出，只让下一次真实请求验证恢复，不另建探测任务
        let probing = self.recovering.load(Ordering::Acquire);
        let count = if probing { MAX_TOTAL_WAITING as u32 } else { 1 };
        let _permit = self
            .slots
            .try_acquire_many(count)
            .map_err(|_| ReadError::Busy)?;
        // 读取状态和取得名额之间，其他线程可能已经报告超时
        if !probing && self.recovering.load(Ordering::Acquire) {
            return Err(ReadError::Busy);
        }
        match tokio::time::timeout(timeout, work).await {
            Ok(result) => {
                // 正常完成的业务拒绝也证明查询已能在截止前返回
                if probing {
                    self.recovering.store(false, Ordering::Release);
                }
                Ok(result)
            }
            Err(source) => {
                self.recovering.store(true, Ordering::Release);
                Err(ReadError::Timeout(source))
            }
        }
    }
}
