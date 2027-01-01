//! 按消息类型解码载荷前缀并恢复独立的二进制正文

use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt as _};

use crate::{Frame, FrameError, FrameHeader, Message};

use super::{body_length, check_metadata_length, fault::FaultData, read_payload};

async fn read_json<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
    bytes: usize,
) -> Result<T, FrameError> {
    let data = read_payload(reader, bytes).await?;
    let started = tracing::enabled!(tracing::Level::TRACE).then(std::time::Instant::now);
    let value = serde_json::from_slice(&data)?;
    if let Some(started) = started {
        tracing::trace!(
            event = "plugin.rpc.decode",
            json_bytes = bytes,
            decode_us = started.elapsed().as_micros() as u64,
            "插件 RPC 数据段解码完成"
        );
    }
    Ok(value)
}

/// 完整读取一帧，I/O 分块不限制普通调用正文总量
pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Frame, FrameError> {
    let header_bytes = reader.read_u32().await? as usize;
    read_body(reader, header_bytes, usize::MAX)
        .await
        .map(|(frame, _)| frame)
}

pub(super) async fn read_body<R: AsyncRead + Unpin>(
    reader: &mut R,
    header_bytes: usize,
    chunk: usize,
) -> Result<(Frame, usize), FrameError> {
    let total = usize::try_from(reader.read_u64().await?).map_err(|_| FrameError::Length)?;
    check_metadata_length(header_bytes)?;
    let header = serde_json::from_slice::<FrameHeader>(&read_payload(reader, header_bytes).await?)
        .map_err(FrameError::Metadata)?;
    let body_bytes = body_length(&header, total)?;
    let message = match header {
        FrameHeader::Hello { data_bytes } => Message::Hello {
            handshake: read_json(reader, data_bytes).await?,
        },
        FrameHeader::Ready {
            protocol_version,
            incarnation,
            call_budgets,
        } => Message::Ready {
            protocol_version,
            incarnation,
            call_budgets,
        },
        FrameHeader::Call {
            id,
            method,
            context_bytes,
            data_bytes,
        } => Message::Call {
            id,
            method,
            context: read_json(reader, context_bytes).await?,
            params: read_json(reader, data_bytes).await?,
        },
        FrameHeader::Result { id, data_bytes } => Message::Result {
            id,
            result: read_json(reader, data_bytes).await?,
        },
        FrameHeader::Callback {
            id,
            parent_id,
            method,
            data_bytes,
        } => Message::Callback {
            id,
            parent_id,
            method,
            params: read_json(reader, data_bytes).await?,
        },
        FrameHeader::End { id, data_bytes: 0 } => Message::End { id, error: None },
        FrameHeader::Error { id, data_bytes } | FrameHeader::End { id, data_bytes } => {
            let data = read_json::<FaultData<'_>>(reader, data_bytes).await?;
            let error = data.finish(reader, body_bytes).await?;
            return Ok((
                Frame::control(if matches!(header, FrameHeader::Error { .. }) {
                    Message::Error { id, error }
                } else {
                    Message::End {
                        id,
                        error: Some(error),
                    }
                }),
                0,
            ));
        }
        FrameHeader::Suspend { id, epoch } => Message::Suspend { id, epoch },
        FrameHeader::Resume { id, epoch } => Message::Resume { id, epoch },
        FrameHeader::Resumed { id, epoch } => Message::Resumed { id, epoch },
        FrameHeader::CallbackConsumed { id, parent_id } => {
            Message::CallbackConsumed { id, parent_id }
        }
        FrameHeader::Cancel { id } => Message::Cancel { id },
        FrameHeader::Cancelled { id } => Message::Cancelled { id },
        FrameHeader::Stream { id, sequence, more } => Message::Stream { id, sequence, more },
        FrameHeader::Credit { id, bytes, frames } => Message::Credit { id, bytes, frames },
        FrameHeader::Quiesce {} => Message::Quiesce,
        FrameHeader::Shutdown {} => Message::Shutdown,
    };
    let first = if matches!(message, Message::Call { .. }) {
        body_bytes.min(chunk)
    } else {
        body_bytes
    };
    Ok((
        Frame {
            message,
            payload: read_payload(reader, first).await?,
        },
        body_bytes - first,
    ))
}
