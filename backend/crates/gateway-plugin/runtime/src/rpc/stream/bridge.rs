//! 将插件 RPC 流消息桥接为有界接收流，并归还消费信用

use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, mpsc, oneshot};

use gateway_plugin_sdk::{MAX_STREAM_EVENT_BYTES, client::CallDeadline};

use super::super::{RpcError, RpcReply, RpcSession, Shared};
use super::flow_control::ReceiveWindow;

struct Fragment {
    payload: Vec<u8>,
    more: bool,
}

pub(in crate::rpc) struct StreamIngress {
    chunks: mpsc::Sender<Fragment>,
    terminal: oneshot::Sender<Result<(), RpcError>>,
    window: ReceiveWindow,
}

pub(in crate::rpc) struct StreamReceiver {
    chunks: mpsc::Receiver<Fragment>,
    terminal: oneshot::Receiver<Result<(), RpcError>>,
    // 保存在流中，取消单次 next 不能丢弃已经消费并归还信用的分片
    partial: Vec<u8>,
}

impl StreamReceiver {
    fn append(&mut self, fragment: Fragment) -> Result<Option<Vec<u8>>, RpcError> {
        let Fragment { payload, more } = fragment;
        if self.partial.is_empty() {
            self.partial = payload;
        } else {
            let required = self.partial.len() + payload.len();
            // 入口已经校验累计长度，扩容时也不为下一个事件预留空间
            if required > self.partial.capacity() {
                let capacity = (self.partial.capacity() * 2)
                    .max(required)
                    .min(MAX_STREAM_EVENT_BYTES);
                self.partial
                    .try_reserve_exact(capacity - self.partial.len())
                    .map_err(|_| RpcError::Capacity)?;
            }
            self.partial.extend_from_slice(&payload);
        }
        Ok((!more).then(|| std::mem::take(&mut self.partial)))
    }
}

impl StreamIngress {
    pub fn new(bytes: u32, frames: u32) -> (Self, StreamReceiver) {
        let (chunks, received) = mpsc::channel(frames as usize);
        let (terminal, ended) = oneshot::channel();
        (
            Self {
                chunks,
                terminal,
                window: ReceiveWindow::new(bytes, frames),
            },
            StreamReceiver {
                chunks: received,
                terminal: ended,
                partial: Vec::new(),
            },
        )
    }

    pub fn receive(&mut self, sequence: u64, more: bool, payload: Vec<u8>) -> Result<(), RpcError> {
        self.window.receive(sequence, payload.len(), more)?;
        self.chunks
            .try_send(Fragment { payload, more })
            .map_err(|_| RpcError::Protocol(None))
    }

    pub fn has_partial_event(&self) -> bool {
        self.window.has_partial_event()
    }

    pub fn release(&mut self, bytes: u32) -> bool {
        self.window.release(bytes)
    }

    pub fn take_credit(&mut self) -> (u32, u32) {
        self.window.take_credit()
    }

    pub fn finish(self, result: Result<(), RpcError>) {
        let _ = self.terminal.send(result);
    }
}

/// 消费者读取后才补充窗口；终态走独立通道，不会排在满数据队列后等待
pub struct RpcStream {
    pub initial: RpcReply,
    pub(in crate::rpc) receiver: Option<StreamReceiver>,
    pub(crate) deadline: CallDeadline,
    pub(crate) id: u64,
    pub(crate) shared: Arc<Shared>,
    pub(crate) _slot: Arc<OwnedSemaphorePermit>,
    pub(crate) _session: Arc<RpcSession>,
}

impl RpcStream {
    /// 每次只交付一个完整事件，等待后续分片时可安全取消本次读取
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>, RpcError> {
        let Some(receiver) = &mut self.receiver else {
            return Ok(None);
        };
        loop {
            let fragment = tokio::select! {
                biased;
                () = self.deadline.wait() => {
                    self.shared.cancel(self.id, RpcError::Timeout);
                    self.receiver = None;
                    return Err(RpcError::Timeout);
                }
                chunk = receiver.chunks.recv() => chunk,
            };
            let Some(fragment) = fragment else {
                // 成功终态已由入口校验完整性，错误终态丢弃残片并保留原始错误
                let terminal = (&mut receiver.terminal).await;
                self.receiver = None;
                terminal.map_err(|_| RpcError::Closed(None))??;
                return Ok(None);
            };
            let bytes = fragment.payload.len() as u32;
            let event = match receiver.append(fragment) {
                Ok(event) => event,
                Err(error) => {
                    self.shared.cancel(self.id, error.clone());
                    self.receiver = None;
                    return Err(error);
                }
            };
            self.shared.release_stream_credit(self.id, bytes)?;
            if event.is_some() {
                return Ok(event);
            }
        }
    }
}

impl Drop for RpcStream {
    fn drop(&mut self) {
        self.shared.cancel(self.id, RpcError::Cancelled);
    }
}
