//! 在完整帧或 Call 正文分片边界调度控制消息、新调用和待续写调用

use std::{collections::VecDeque, sync::Arc, time::Instant};

use gateway_plugin_sdk::{
    Frame, FrameError, FrameHeader, Message,
    client::{CallTransport, CallWriter, EncodedFrame, FrameBudget},
};
use tokio::{
    io::AsyncWrite,
    sync::{OwnedSemaphorePermit, mpsc},
};

use super::{RpcError, RpcLimits, Shared};

const MAX_FRESH_CALLS: usize = 4;

/// 从总预算划出一小段给可一次写完的短调用，避免大帧独占或阻挡信号量队首
pub(super) struct CallBudget {
    main: FrameBudget,
    small: Option<(usize, FrameBudget)>,
}

impl CallBudget {
    pub(super) fn new(limits: RpcLimits) -> Result<Self, RpcError> {
        let total = limits.maximum_queued_payload_bytes;
        let chunk = limits.call_chunk_bytes;
        let reserved = if chunk > 0 && total >= 2 * chunk {
            (total / 16).clamp(chunk, 1024 * 1024)
        } else {
            0
        };
        // 协商分片后发送端的在途大帧不得超过 SDK 重组预算
        let main = if chunk == 0 {
            total
        } else {
            (total - reserved).min(FrameBudget::DEFAULT_BYTES)
        };
        Ok(Self {
            main: FrameBudget::new(main).ok_or(RpcError::Context(None))?,
            small: FrameBudget::new(reserved).map(|lane| (chunk, lane)),
        })
    }

    pub(super) async fn reserve(&self, size: usize) -> Result<OwnedSemaphorePermit, RpcError> {
        let lane = match &self.small {
            Some((threshold, lane)) if size <= *threshold => lane,
            _ => &self.main,
        };
        lane.reserve_bytes(size as u64)
            .await
            .map_err(|_| RpcError::Closed(None))
    }

    pub(super) fn reserved_bytes(&self) -> usize {
        self.main.reserved_bytes()
            + self
                .small
                .as_ref()
                .map_or(0, |(_, lane)| lane.reserved_bytes())
    }
}

pub(super) struct QueuedCall {
    id: u64,
    body: CallWriter,
    _bytes: OwnedSemaphorePermit,
    streaming: bool,
    queued_at: Instant,
}

impl QueuedCall {
    pub(super) fn new(
        id: u64,
        frame: EncodedFrame,
        bytes: OwnedSemaphorePermit,
        streaming: bool,
    ) -> Self {
        Self {
            id,
            body: CallWriter::new(frame),
            _bytes: bytes,
            streaming,
            queued_at: Instant::now(),
        }
    }
}

pub(super) async fn run<W: AsyncWrite + Unpin>(
    writer: W,
    data: mpsc::Receiver<QueuedCall>,
    control: mpsc::Receiver<EncodedFrame>,
    transport: CallTransport,
    shared: Arc<Shared>,
) {
    let mut stopped = shared.stopped.subscribe();
    if *stopped.borrow() {
        return;
    }
    tokio::select! {
        biased;
        _ = stopped.changed() => {}
        result = pump(writer, data, control, transport, &shared) => {
            shared.fail(RpcError::Closed(result.err().map(gateway_core::error::ErrorSource::new)));
        }
    }
}

async fn pump<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut data: mpsc::Receiver<QueuedCall>,
    mut control: mpsc::Receiver<EncodedFrame>,
    transport: CallTransport,
    shared: &Shared,
) -> Result<(), FrameError> {
    let mut partial = VecDeque::<QueuedCall>::new();
    let mut fresh = 0;
    loop {
        // 有续片时至多连续启动四个新调用，已有大调用轮流推进
        let mut call: QueuedCall = tokio::select! {
            biased;
            frame = control.recv() => {
                let Some(frame) = frame else { return Ok(()) };
                match frame.header() {
                    FrameHeader::Cancel { id } => {
                        partial.retain(|call| call.id != *id);
                        frame.write(&mut writer).await?;
                        shared.cancellation_transmitted(*id);
                    }
                    FrameHeader::Credit { id, .. } => credit(&mut writer, shared, *id).await?,
                    _ => frame.write(&mut writer).await?,
                }
                continue;
            },
            call = data.recv(), if partial.is_empty() || fresh < MAX_FRESH_CALLS => {
                let Some(call) = call else { return Ok(()) };
                if !shared.mark_transmitted(call.id) {
                    continue;
                }
                tracing::debug!(
                    event = "plugin.rpc.write_started",
                    payload_bytes = call.body.frame().payload_bytes(),
                    queue_us = call.queued_at.elapsed().as_micros() as u64,
                    "插件调用开始写入"
                );
                if partial.is_empty() {
                    fresh = 0;
                } else {
                    fresh += 1;
                }
                call
            },
            () = std::future::ready(()), if !partial.is_empty() => {
                fresh = 0;
                partial.pop_front().ok_or(FrameError::Length)?
            }
        };
        if !call.body.write_next(&mut writer, transport).await? {
            partial.push_back(call);
        } else if call.streaming {
            // 初始信用必须跟在整个 Call 之后，避免 SDK 尚未建流就收到 Credit
            credit(&mut writer, shared, call.id).await?;
        }
    }
}

async fn credit(
    writer: &mut (impl AsyncWrite + Unpin),
    shared: &Shared,
    id: u64,
) -> Result<(), FrameError> {
    if let Some((bytes, frames)) = shared.take_stream_credit(id) {
        let frame = EncodedFrame::new(Frame::control(Message::Credit { id, bytes, frames }))?;
        frame.write(writer).await?;
    }
    Ok(())
}
