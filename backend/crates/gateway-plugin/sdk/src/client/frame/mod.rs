//! 插件帧的分段编解码与传输边界

mod chunks;
mod decode;
mod encode;
mod fault;
mod json;
mod queue;

use crate::{FrameError, FrameHeader, MAX_STREAM_EVENT_BYTES};
use tokio::io::{AsyncRead, AsyncReadExt as _};

pub(super) use chunks::CallReader;
pub use chunks::{CallTransport, CallWriter};
pub use decode::read_frame;
pub use encode::{EncodedFrame, PreparedCall, validate_frame, write_frame};
pub use queue::FrameBudget;

const MAX_METADATA_BYTES: usize = 64 * 1024;
const IO_CHUNK_BYTES: usize = 256 * 1024;

fn check_metadata_length(bytes: usize) -> Result<(), FrameError> {
    if bytes == 0 {
        return Err(FrameError::Length);
    }
    if bytes > MAX_METADATA_BYTES {
        return Err(FrameError::TooLarge {
            section: "frame header",
            actual: bytes,
            maximum: MAX_METADATA_BYTES,
        });
    }
    Ok(())
}

/// 在读取任何载荷前同时校验所有前缀长度，避免越过帧边界
fn body_length(header: &FrameHeader, total: usize) -> Result<usize, FrameError> {
    let (context, data) = match header {
        FrameHeader::Call {
            context_bytes,
            data_bytes,
            ..
        } if *context_bytes > 0 => (*context_bytes, *data_bytes),
        FrameHeader::Call { .. } => return Err(FrameError::Length),
        FrameHeader::Hello { data_bytes } if *data_bytes != total => {
            return Err(FrameError::Length);
        }
        FrameHeader::End { data_bytes: 0, .. } if total == 0 => return Ok(0),
        FrameHeader::Hello { data_bytes }
        | FrameHeader::Result { data_bytes, .. }
        | FrameHeader::Callback { data_bytes, .. }
        | FrameHeader::Error { data_bytes, .. }
        | FrameHeader::End { data_bytes, .. } => (0, *data_bytes),
        FrameHeader::Stream { .. } if total == 0 => return Err(FrameError::Length),
        FrameHeader::Stream { .. } if total > MAX_STREAM_EVENT_BYTES => {
            return Err(FrameError::TooLarge {
                section: "stream fragment",
                actual: total,
                maximum: MAX_STREAM_EVENT_BYTES,
            });
        }
        FrameHeader::Stream { .. } => return Ok(total),
        _ if total == 0 => return Ok(0),
        _ => return Err(FrameError::Length),
    };
    if data == 0 {
        return Err(FrameError::Length);
    }
    total
        .checked_sub(context)
        .and_then(|n| n.checked_sub(data))
        .ok_or(FrameError::Length)
}

async fn read_payload<R: AsyncRead + Unpin>(
    reader: &mut R,
    payload_len: usize,
) -> Result<Vec<u8>, FrameError> {
    let mut payload = Vec::new();
    append_payload(reader, &mut payload, payload_len).await?;
    Ok(payload)
}

async fn append_payload<R: AsyncRead + Unpin>(
    reader: &mut R,
    payload: &mut Vec<u8>,
    payload_len: usize,
) -> Result<(), FrameError> {
    // 按实际读取进度分配，避免仅凭对端声明的大长度立即占满内存
    while payload.len() < payload_len {
        let amount = (payload_len - payload.len()).min(IO_CHUNK_BYTES);
        payload
            .try_reserve(amount)
            .map_err(|_| FrameError::Io(std::io::Error::from(std::io::ErrorKind::OutOfMemory)))?;
        // 直接读入预留空间，按本段限长，避免整段清零或把下一帧读进多余容量
        let mut chunk = reader.take(amount as u64);
        while chunk.limit() != 0 {
            if chunk.read_buf(payload).await? == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
            }
        }
    }
    Ok(())
}
