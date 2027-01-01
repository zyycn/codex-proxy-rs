//! 帧入队前只编码一次，写泵逐段写入，避免复制二进制正文

use bytes::Bytes;
use tokio::io::{AsyncWrite, AsyncWriteExt as _};

use crate::{FaultResponse, Frame, FrameError, FrameHeader, Message};

use super::{IO_CHUNK_BYTES, body_length, check_metadata_length, fault, json::encode_json};

/// 排队时释放原始配置、上下文和业务 JSON
pub struct EncodedFrame {
    sections: Sections,
    payload: Bytes,
    response: Option<Box<FaultResponse>>,
}

struct Sections {
    header: FrameHeader,
    metadata: Vec<u8>,
    context: Vec<u8>,
    data: Vec<u8>,
    total: u64,
}

impl EncodedFrame {
    pub fn new(frame: Frame) -> Result<Self, FrameError> {
        Self::from_parts(frame.message, frame.payload.into())
    }

    /// 消息与共享正文分别交付，分片共用底层缓冲区，写出时只访问当前范围
    pub fn from_parts(message: Message, payload: Bytes) -> Result<Self, FrameError> {
        let sections = Sections::encode(&message, &payload)?;
        let response = match message {
            Message::Error { error, .. }
            | Message::End {
                error: Some(error), ..
            } => error.response,
            _ => None,
        };
        Ok(Self {
            sections,
            payload,
            response,
        })
    }

    /// 包含上下文、参数及二进制段的已编码载荷字节数，不含帧头
    #[must_use]
    pub fn payload_bytes(&self) -> u64 {
        self.sections.total
    }

    /// 写泵按消息类别和关联 ID 处理发送、取消与流控
    #[must_use]
    pub fn header(&self) -> &FrameHeader {
        &self.sections.header
    }

    pub(super) fn body(&self) -> &[u8] {
        &self.payload
    }

    pub(super) async fn write_start<W: AsyncWrite + Unpin>(
        &self,
        writer: &mut W,
        len: usize,
    ) -> Result<(), FrameError> {
        self.sections
            .write(writer, &self.payload[..len], None)
            .await
    }

    pub async fn write<W: AsyncWrite + Unpin>(&self, writer: &mut W) -> Result<(), FrameError> {
        self.sections
            .write(writer, &self.payload, self.response.as_deref())
            .await
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &Frame,
) -> Result<(), FrameError> {
    Sections::encode(&frame.message, &frame.payload)?
        .write(writer, &frame.payload, response(&frame.message))
        .await
}

/// 在发送前完成与实际写入相同的校验
pub fn validate_frame(frame: &Frame) -> Result<(), FrameError> {
    Sections::encode(&frame.message, &frame.payload).map(drop)
}

fn response(message: &Message) -> Option<&FaultResponse> {
    match message {
        Message::Error { error, .. }
        | Message::End {
            error: Some(error), ..
        } => error.response.as_deref(),
        _ => None,
    }
}

fn binary_parts<'a>(
    payload: &'a [u8],
    response: Option<&'a FaultResponse>,
) -> impl Iterator<Item = &'a [u8]> {
    std::iter::once(payload).chain(response.into_iter().flat_map(|value| {
        value
            .content_type
            .as_deref()
            .into_iter()
            .chain(value.headers.iter().map(|header| header.value.as_slice()))
            .chain(std::iter::once(value.body.as_slice()))
    }))
}

impl Sections {
    fn encode(message: &Message, payload: &[u8]) -> Result<Self, FrameError> {
        let mut context = Vec::new();
        let mut data = Vec::new();
        let header = match message {
            Message::Hello { handshake } => {
                data = encode_json(handshake)?;
                FrameHeader::Hello {
                    data_bytes: data.len(),
                }
            }
            Message::Ready {
                protocol_version,
                incarnation,
                call_budgets,
            } => FrameHeader::Ready {
                protocol_version: *protocol_version,
                incarnation: incarnation.clone(),
                call_budgets: call_budgets.clone(),
            },
            Message::Call {
                id,
                method,
                context: call,
                params,
            } => {
                context = encode_json(call)?;
                data = encode_json(params)?;
                FrameHeader::Call {
                    id: *id,
                    method: method.clone(),
                    context_bytes: context.len(),
                    data_bytes: data.len(),
                }
            }
            Message::Result { id, result } => {
                data = encode_json(result)?;
                FrameHeader::Result {
                    id: *id,
                    data_bytes: data.len(),
                }
            }
            Message::Callback {
                id,
                parent_id,
                method,
                params,
            } => {
                data = encode_json(params)?;
                FrameHeader::Callback {
                    id: *id,
                    parent_id: *parent_id,
                    method: method.clone(),
                    data_bytes: data.len(),
                }
            }
            Message::Error { id, error } => {
                data = fault::encode(error)?;
                FrameHeader::Error {
                    id: *id,
                    data_bytes: data.len(),
                }
            }
            Message::End { id, error } => {
                if let Some(error) = error {
                    data = fault::encode(error)?;
                }
                FrameHeader::End {
                    id: *id,
                    data_bytes: data.len(),
                }
            }
            Message::Suspend { id, epoch } => FrameHeader::Suspend {
                id: *id,
                epoch: *epoch,
            },
            Message::Resume { id, epoch } => FrameHeader::Resume {
                id: *id,
                epoch: *epoch,
            },
            Message::Resumed { id, epoch } => FrameHeader::Resumed {
                id: *id,
                epoch: *epoch,
            },
            Message::CallbackConsumed { id, parent_id } => FrameHeader::CallbackConsumed {
                id: *id,
                parent_id: *parent_id,
            },
            Message::Cancel { id } => FrameHeader::Cancel { id: *id },
            Message::Cancelled { id } => FrameHeader::Cancelled { id: *id },
            Message::Stream { id, sequence, more } => FrameHeader::Stream {
                id: *id,
                sequence: *sequence,
                more: *more,
            },
            Message::Credit { id, bytes, frames } => FrameHeader::Credit {
                id: *id,
                bytes: *bytes,
                frames: *frames,
            },
            Message::Quiesce => FrameHeader::Quiesce {},
            Message::Shutdown => FrameHeader::Shutdown {},
        };
        if !payload.is_empty()
            && matches!(header, FrameHeader::Error { .. } | FrameHeader::End { .. })
        {
            return Err(FrameError::Length);
        }
        Self::assemble(header, context, data, payload, response(message))
    }

    fn assemble(
        header: FrameHeader,
        context: Vec<u8>,
        data: Vec<u8>,
        payload: &[u8],
        fault: Option<&FaultResponse>,
    ) -> Result<Self, FrameError> {
        let metadata = encode_json(&header).map_err(FrameError::Metadata)?;
        check_metadata_length(metadata.len())?;
        let total = [context.as_slice(), data.as_slice()]
            .into_iter()
            .chain(binary_parts(payload, fault))
            .try_fold(0_usize, |n, part| n.checked_add(part.len()))
            .ok_or(FrameError::Length)?;
        body_length(&header, total)?;
        let total = u64::try_from(total).map_err(|_| FrameError::Length)?;
        Ok(Self {
            header,
            metadata,
            context,
            data,
            total,
        })
    }

    async fn write<W: AsyncWrite + Unpin>(
        &self,
        writer: &mut W,
        payload: &[u8],
        response: Option<&FaultResponse>,
    ) -> Result<(), FrameError> {
        let metadata_len = u32::try_from(self.metadata.len()).map_err(|_| FrameError::Length)?;
        writer.write_u32(metadata_len).await?;
        writer.write_u64(self.total).await?;
        writer.write_all(&self.metadata).await?;
        for part in [self.context.as_slice(), self.data.as_slice()]
            .into_iter()
            .chain(binary_parts(payload, response))
        {
            for chunk in part.chunks(IO_CHUNK_BYTES) {
                writer.write_all(chunk).await?;
            }
        }
        writer.flush().await?;
        Ok(())
    }
}

/// 先编码可变大小的参数，等取得队列额度后才分配有序调用编号
pub struct PreparedCall {
    data: Vec<u8>,
    payload: Bytes,
    context: crate::CallContext,
    maximum: usize,
}

impl PreparedCall {
    pub fn new(
        mut context: crate::CallContext,
        params: &serde_json::Value,
        payload: Bytes,
    ) -> Result<Self, FrameError> {
        let data = encode_json(params)?;
        // 以最长十进制 ID 估算上界，实际占用在入队时归还差值
        context.call_id = u64::MAX;
        let maximum = encode_json(&context)?
            .len()
            .checked_add(data.len())
            .and_then(|n| n.checked_add(payload.len()))
            .ok_or(FrameError::Length)?;
        Ok(Self {
            data,
            payload,
            context,
            maximum,
        })
    }

    #[must_use]
    pub const fn maximum_bytes(&self) -> usize {
        self.maximum
    }

    pub fn bind(
        mut self,
        id: u64,
        method: &str,
    ) -> Result<(crate::CallContext, EncodedFrame), FrameError> {
        self.context.call_id = id;
        let context = encode_json(&self.context)?;
        let header = FrameHeader::Call {
            id,
            method: method.to_owned(),
            context_bytes: context.len(),
            data_bytes: self.data.len(),
        };
        let sections = Sections::assemble(header, context, self.data, &self.payload, None)?;
        Ok((
            self.context,
            EncodedFrame {
                sections,
                payload: self.payload,
                response: None,
            },
        ))
    }
}
