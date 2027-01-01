//! 会话输出队列、控制帧预留与唯一串行写泵

use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
};

use tokio::{
    io::AsyncWrite,
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch},
};

use crate::{Frame, FrameHeader};

use super::super::frame::{EncodedFrame, FrameBudget};
use super::{CallCancellation, CallDeadline, SessionError};

// 只调度队首附近的完整帧，限制争用时每次选择的工作量
const LOOKAHEAD: usize = 64;
const MAXIMUM_BYPASSES: usize = 8;

#[derive(Clone)]
pub(super) struct Output {
    sender: mpsc::Sender<Outbound>,
    queue_slots: Arc<Semaphore>,
    data_slots: Arc<Semaphore>,
    data_bytes: FrameBudget,
    failed: watch::Sender<bool>,
}

impl Output {
    pub(super) fn new(
        queue_capacity: usize,
        data_capacity: usize,
        data_bytes: FrameBudget,
    ) -> (Self, mpsc::Receiver<Outbound>) {
        let (sender, receiver) = mpsc::channel(queue_capacity);
        let output = Self {
            sender,
            queue_slots: Arc::new(Semaphore::new(queue_capacity)),
            data_slots: Arc::new(Semaphore::new(data_capacity)),
            data_bytes,
            failed: watch::channel(false).0,
        };
        (output, receiver)
    }

    pub(super) async fn send_data(&self, frame: EncodedFrame) -> Result<(), SessionError> {
        let permit = Arc::clone(&self.data_slots)
            .acquire_owned()
            .await
            .map_err(|_| SessionError::Closed)?;
        let bytes = self
            .data_bytes
            .reserve(&frame)
            .await
            .map_err(|_| SessionError::Closed)?;
        // 前瞻取出的帧仍占排队名额，取得名额后通道一定有空间
        let queue_slot = Arc::clone(&self.queue_slots)
            .acquire_owned()
            .await
            .map_err(|_| SessionError::Closed)?;
        self.sender
            .try_send(Outbound {
                frame,
                queue_slot,
                _data_slot: Some((permit, bytes)),
            })
            .map_err(|_| SessionError::Closed)
    }

    pub(super) async fn send_data_until(
        &self,
        frame: EncodedFrame,
        deadline: &CallDeadline,
        cancellation: &CallCancellation,
    ) -> Result<(), SessionError> {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(SessionError::Cancelled),
            () = deadline.wait() => Err(SessionError::Timeout),
            result = self.send_data(frame) => result,
        }
    }

    pub(super) fn send_control(&self, frame: Frame) -> Result<(), SessionError> {
        self.send_encoded_control(EncodedFrame::new(frame)?)
    }

    pub(super) fn send_encoded_control(&self, frame: EncodedFrame) -> Result<(), SessionError> {
        // 析构路径也会提交资源确认，队列耗尽不能静默丢失生命周期消息
        let failed = || {
            self.failed.send_replace(true);
            SessionError::Capacity
        };
        let queue_slot = Arc::clone(&self.queue_slots)
            .try_acquire_owned()
            .map_err(|_| failed())?;
        self.sender
            .try_send(Outbound {
                frame,
                queue_slot,
                _data_slot: None,
            })
            .map_err(|_| failed())
    }

    pub(super) async fn failed(&self) {
        let mut failed = self.failed.subscribe();
        let _ = failed.wait_for(|failed| *failed).await;
    }
}

pub(super) struct Outbound {
    frame: EncodedFrame,
    queue_slot: OwnedSemaphorePermit,
    _data_slot: Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)>,
}

impl Outbound {
    fn priority(&self) -> bool {
        matches!(
            self.frame.header(),
            FrameHeader::Suspend { .. }
                | FrameHeader::Resume { .. }
                | FrameHeader::Cancelled { .. }
                | FrameHeader::CallbackConsumed { .. }
                | FrameHeader::End { data_bytes: 0, .. }
        )
    }

    fn parent(&self) -> Option<u64> {
        match *self.frame.header() {
            FrameHeader::Callback { parent_id, .. }
            | FrameHeader::CallbackConsumed { parent_id, .. } => Some(parent_id),
            FrameHeader::Result { id, .. }
            | FrameHeader::Error { id, .. }
            | FrameHeader::Stream { id, .. }
            | FrameHeader::End { id, .. }
            | FrameHeader::Suspend { id, .. }
            | FrameHeader::Resume { id, .. }
            | FrameHeader::Cancelled { id } => Some(id),
            // 未参与调度的消息保留原顺序，不允许其他消息越过
            _ => None,
        }
    }
}

struct Pending {
    frames: VecDeque<Outbound>,
    parents: HashSet<u64>,
    priority_count: usize,
    bypasses: usize,
}

impl Pending {
    fn push(&mut self, frame: Outbound) {
        self.priority_count += usize::from(frame.priority());
        self.frames.push_back(frame);
    }

    async fn next(&mut self, received: &mut mpsc::Receiver<Outbound>) -> Option<Outbound> {
        if self.frames.is_empty() {
            let frame = received.recv().await?;
            if received.is_empty() {
                return Some(frame);
            }
            self.push(frame);
        }
        while self.frames.len() < LOOKAHEAD {
            let Ok(frame) = received.try_recv() else {
                break;
            };
            self.push(frame);
        }
        let mut position = 0;
        if self.priority_count > 0 && self.bypasses < MAXIMUM_BYPASSES {
            self.parents.clear();
            // 只提前发送各父调用的第一帧，所有回调请求仍按全局编号顺序写出
            for (index, frame) in self.frames.iter().enumerate() {
                let Some(parent) = frame.parent() else {
                    break;
                };
                if self.parents.insert(parent) && frame.priority() {
                    position = index;
                    break;
                }
            }
        }
        let frame = self.frames.remove(position)?;
        self.priority_count -= usize::from(frame.priority());
        self.bypasses = if position == 0 { 0 } else { self.bypasses + 1 };
        Some(frame)
    }
}

pub(super) async fn writer_loop<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut received: mpsc::Receiver<Outbound>,
) -> Result<(), SessionError> {
    let window = received.max_capacity().min(LOOKAHEAD);
    let mut pending = Pending {
        frames: VecDeque::with_capacity(window),
        parents: HashSet::with_capacity(window),
        priority_count: 0,
        bypasses: 0,
    };
    while let Some(outbound) = pending.next(&mut received).await {
        // 排队名额在选中时归还，数据帧数与字节额度仍持有到整帧刷新完毕
        drop(outbound.queue_slot);
        outbound.frame.write(&mut writer).await?;
    }
    Ok(())
}
