//! 按完整载荷字节数约束待写数据帧，控制消息不等待字节额度

use std::sync::Arc;

use tokio::sync::{AcquireError, OwnedSemaphorePermit, Semaphore};

use super::EncodedFrame;

#[derive(Clone)]
pub struct FrameBudget {
    limit: u32,
    bytes: Arc<Semaphore>,
}

impl FrameBudget {
    pub const DEFAULT_BYTES: usize = 16 * 1024 * 1024;

    /// 额度使用本端信号量，不参与对端握手和流信用
    #[must_use]
    pub fn new(bytes: usize) -> Option<Self> {
        if bytes == 0 || bytes > Semaphore::MAX_PERMITS {
            return None;
        }
        Some(Self {
            limit: bytes.try_into().ok()?,
            bytes: Arc::new(Semaphore::new(bytes)),
        })
    }

    /// 大于预算的单帧独占队列，不能因排队预算拒绝合法的大正文
    /// 调用方持有额度直到写完、取消或丢弃该帧
    pub async fn reserve(
        &self,
        frame: &EncodedFrame,
    ) -> Result<OwnedSemaphorePermit, AcquireError> {
        self.reserve_bytes(frame.payload_bytes()).await
    }

    /// Call 在确定编号前可按完整载荷上界申请
    pub async fn reserve_bytes(&self, bytes: u64) -> Result<OwnedSemaphorePermit, AcquireError> {
        let bytes = bytes.min(u64::from(self.limit)) as u32;
        self.bytes.clone().acquire_many_owned(bytes).await
    }

    #[must_use]
    pub fn reserved_bytes(&self) -> usize {
        self.limit as usize - self.bytes.available_permits()
    }
}
