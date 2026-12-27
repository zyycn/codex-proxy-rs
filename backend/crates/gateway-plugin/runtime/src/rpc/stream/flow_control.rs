//! 插件流的字节与帧数窗口校验、序号推进及信用归还

use gateway_plugin_sdk::MAX_STREAM_EVENT_BYTES;

use super::super::RpcError;

/// 字节与帧数一起授予，避免攻击者用大量单字节分块突破队列上限
pub(super) struct ReceiveWindow {
    bytes: u32,
    frames: u32,
    queued_bytes: u32,
    queued_frames: u32,
    next_sequence: u64,
    pending_bytes: usize,
}

impl ReceiveWindow {
    pub fn new(bytes: u32, frames: u32) -> Self {
        Self {
            bytes: 0,
            frames: 0,
            queued_bytes: bytes,
            queued_frames: frames,
            next_sequence: 0,
            pending_bytes: 0,
        }
    }

    pub fn has_partial_event(&self) -> bool {
        self.pending_bytes != 0
    }

    pub fn receive(&mut self, sequence: u64, bytes: usize, more: bool) -> Result<(), RpcError> {
        // 信用随分片归还，单个事件的累计长度只在最后一片到达后重置
        let total = self.pending_bytes.saturating_add(bytes);
        if total > MAX_STREAM_EVENT_BYTES || (more && total == MAX_STREAM_EVENT_BYTES) {
            return Err(RpcError::Protocol(None));
        }
        let bytes = u32::try_from(bytes).map_err(|_| RpcError::Protocol(None))?;
        if sequence != self.next_sequence || bytes == 0 || bytes > self.bytes || self.frames == 0 {
            return Err(RpcError::Protocol(None));
        }
        self.next_sequence = self
            .next_sequence
            .checked_add(1)
            .ok_or(RpcError::Protocol(None))?;
        self.bytes -= bytes;
        self.frames -= 1;
        self.pending_bytes = if more { total } else { 0 };
        Ok(())
    }

    /// 每个分片最多归还一次，待发和剩余信用之和不超过初始窗口
    pub fn release(&mut self, bytes: u32) -> bool {
        self.queued_bytes += bytes;
        self.queued_frames += 1;
        self.queued_frames == 1
    }

    /// 写循环取走待发信用时才扩展接收窗口
    pub fn take_credit(&mut self) -> (u32, u32) {
        let bytes = std::mem::take(&mut self.queued_bytes);
        let frames = std::mem::take(&mut self.queued_frames);
        self.bytes += bytes;
        self.frames += frames;
        (bytes, frames)
    }
}
