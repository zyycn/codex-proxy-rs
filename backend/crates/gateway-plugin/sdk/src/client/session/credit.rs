//! 响应流字节与帧信用的唯一状态和等待唤醒

use std::sync::Mutex;

use super::{CallCancellation, CallDeadline, SessionError};

#[derive(Default)]
pub(super) struct CreditWindow {
    state: Mutex<CreditState>,
    changed: tokio::sync::Notify,
}

#[derive(Default)]
struct CreditState {
    bytes: u64,
    frames: u64,
    maximum_bytes: u64,
}

impl CreditWindow {
    pub(super) fn grant(&self, bytes: u32, frames: u32) -> Result<(), SessionError> {
        if bytes == 0 || frames == 0 {
            return Err(SessionError::Protocol);
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.bytes = state
            .bytes
            .checked_add(u64::from(bytes))
            .ok_or(SessionError::Protocol)?;
        state.frames = state
            .frames
            .checked_add(u64::from(frames))
            .ok_or(SessionError::Protocol)?;
        state.maximum_bytes = state.maximum_bytes.max(state.bytes);
        drop(state);
        // 每个调用只有一个顺序消费 Credit 的任务；notify_one 会保留许可，避免
        // grant 恰好发生在状态检查和等待注册之间时丢失唤醒
        self.changed.notify_one();
        Ok(())
    }

    // 只有信用不足才计时，避免每个可直接发送的分片读取系统时钟
    async fn wait(
        changed: impl Future<Output = ()>,
        deadline: &CallDeadline,
        cancellation: &CallCancellation,
    ) -> Result<(), SessionError> {
        let started = tracing::enabled!(tracing::Level::TRACE).then(std::time::Instant::now);
        let result = tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(SessionError::Cancelled),
            () = deadline.wait() => Err(SessionError::Timeout),
            () = changed => Ok(()),
        };
        if let Some(started) = started {
            tracing::trace!(
                event = "plugin.rpc.credit_wait",
                wait_us = started.elapsed().as_micros() as u64,
                interrupted = result.is_err(),
                "插件流信用等待结束"
            );
        }
        result
    }

    /// 分片必须能在初始窗口内独立发出，后续信用只补回已消费的分片
    pub(super) async fn fragment_limit(
        &self,
        configured: usize,
        deadline: &CallDeadline,
        cancellation: &CallCancellation,
    ) -> Result<usize, SessionError> {
        loop {
            let changed = self.changed.notified();
            {
                let state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.bytes > 0 && state.frames > 0 {
                    return Ok(
                        configured.min(usize::try_from(state.maximum_bytes).unwrap_or(usize::MAX))
                    );
                }
            }
            Self::wait(changed, deadline, cancellation).await?;
        }
    }

    pub(super) async fn take(
        &self,
        bytes: u64,
        deadline: &CallDeadline,
        cancellation: &CallCancellation,
    ) -> Result<(), SessionError> {
        loop {
            let changed = self.changed.notified();
            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if bytes > state.maximum_bytes {
                    return Err(SessionError::Protocol);
                }
                if state.bytes >= bytes && state.frames > 0 {
                    state.bytes -= bytes;
                    state.frames -= 1;
                    return Ok(());
                }
            }
            Self::wait(changed, deadline, cancellation).await?;
        }
    }
}
