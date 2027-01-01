//! 协商后仅切分宿主 Call 的二进制正文，保持原有帧、调用身份与业务处理器独立

use std::collections::BTreeMap;

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

use crate::{Frame, FrameError, FrameHeader, Message};

use super::{EncodedFrame, FrameBudget, append_payload, decode::read_body, read_frame};

const ACCEPT: u32 = u32::from_be_bytes(*b"CMX1");
const CONTINUATION: u32 = 0;

/// 宿主通过受管子进程环境发出提议，旧 SDK 直接回复原有 Ready
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallTransport(usize);

impl CallTransport {
    pub const ENV: &'static str = "CPR_RPC_CALL_CHUNK_V1";

    #[must_use]
    pub fn new(bytes: usize) -> Option<Self> {
        match bytes {
            0 | 16384 | 65536 | 131072 | 262144 => Some(Self(bytes)),
            _ => None,
        }
    }

    #[must_use]
    pub const fn chunk_bytes(self) -> usize {
        self.0
    }

    pub(crate) fn offered() -> Self {
        std::env::var(Self::ENV)
            .ok()
            .and_then(|value| value.parse().ok())
            .and_then(Self::new)
            .unwrap_or_default()
    }

    pub(crate) async fn acknowledge(
        self,
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> Result<(), FrameError> {
        if self.0 != 0 {
            writer.write_u32(ACCEPT).await?;
            writer.write_u32(self.0 as u32).await?;
        }
        Ok(())
    }

    /// 仅允许对端确认提议原值，协商标记与合法帧头长度互斥
    pub async fn read_ready(
        self,
        reader: &mut (impl AsyncRead + Unpin),
    ) -> Result<(Frame, Self), FrameError> {
        let first = reader.read_u32().await?;
        if first != ACCEPT {
            let (reply, _) = read_body(reader, first as usize, usize::MAX).await?;
            return Ok((reply, Self::default()));
        }
        if self.0 == 0 || reader.read_u32().await? as usize != self.0 {
            return Err(FrameError::Length);
        }
        Ok((read_frame(reader).await?, self))
    }
}

/// 每次只写一个不可打断的传输单元，写入失败时调用方必须关闭会话
pub struct CallWriter {
    frame: EncodedFrame,
    offset: usize,
}

impl CallWriter {
    #[must_use]
    pub fn new(frame: EncodedFrame) -> Self {
        Self { frame, offset: 0 }
    }

    #[must_use]
    pub const fn frame(&self) -> &EncodedFrame {
        &self.frame
    }

    /// 返回 true 表示整条调用已经写完
    pub async fn write_next(
        &mut self,
        writer: &mut (impl AsyncWrite + Unpin),
        transport: CallTransport,
    ) -> Result<bool, FrameError> {
        let FrameHeader::Call { id, .. } = self.frame.header() else {
            return Err(FrameError::Length);
        };
        let body = self.frame.body();
        if transport.0 == 0 || body.len() <= transport.0 {
            self.frame.write(writer).await?;
            return Ok(true);
        }
        let end = (self.offset.saturating_add(transport.0)).min(body.len());
        if self.offset == 0 {
            self.frame.write_start(writer, end).await?;
        } else {
            writer.write_u32(CONTINUATION).await?;
            writer.write_u64(*id).await?;
            writer.write_all(&body[self.offset..end]).await?;
            writer.flush().await?;
        }
        self.offset = end;
        Ok(end == body.len())
    }
}

struct PartialCall {
    frame: Frame,
    length: usize,
}

/// 按首片检查单调 ID，后续只允许续写尚未完成且未取消的调用
#[derive(Default)]
pub(crate) struct CallReader {
    transport: CallTransport,
    partial: BTreeMap<u64, PartialCall>,
    reserved: usize,
    pub(crate) last_call: u64,
}

impl CallReader {
    pub(crate) fn new(transport: CallTransport) -> Self {
        Self {
            transport,
            ..Self::default()
        }
    }

    fn take(&mut self, id: u64) -> Option<PartialCall> {
        let call = self.partial.remove(&id)?;
        self.reserved -= call.length;
        Some(call)
    }

    pub(crate) async fn next(
        &mut self,
        reader: &mut (impl AsyncRead + Unpin),
    ) -> Result<Frame, FrameError> {
        let chunk = self.transport.0;
        loop {
            let head = reader.read_u32().await?;
            if chunk != 0 && head == CONTINUATION {
                let id = reader.read_u64().await?;
                let call = self.partial.get_mut(&id).ok_or(FrameError::Length)?;
                let payload = &mut call.frame.payload;
                let end = payload.len().saturating_add(chunk).min(call.length);
                append_payload(reader, payload, end).await?;
                if end == call.length {
                    return Ok(self.take(id).ok_or(FrameError::Length)?.frame);
                }
                continue;
            }
            let limit = if chunk == 0 { usize::MAX } else { chunk };
            let (frame, remaining) = read_body(reader, head as usize, limit).await?;
            if let Message::Call { id, .. } = frame.message {
                if id.is_multiple_of(2) || id <= self.last_call {
                    return Err(FrameError::Length);
                }
                self.last_call = id;
                if remaining != 0 {
                    let length = remaining + frame.payload.len();
                    // 单条超大调用可独占重组空间，后续完整小帧不消耗此额度
                    let reserved = self
                        .reserved
                        .checked_add(length)
                        .ok_or(FrameError::Length)?;
                    if self.partial.len() >= 256
                        || (self.reserved != 0 && reserved > FrameBudget::DEFAULT_BYTES)
                    {
                        return Err(FrameError::Length);
                    }
                    self.reserved = reserved;
                    self.partial.insert(id, PartialCall { frame, length });
                    continue;
                }
            } else if let Message::Cancel { id } = frame.message {
                self.take(id);
            } else if let Message::Credit { id, .. } | Message::Resumed { id, .. } = frame.message
                && self.partial.contains_key(&id)
            {
                // 未交付的调用既不能建立流窗口也不能恢复调度
                return Err(FrameError::Length);
            }
            return Ok(frame);
        }
    }
}
