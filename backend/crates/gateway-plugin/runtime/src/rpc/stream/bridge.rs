//! 将插件 RPC 流消息桥接为有界接收流，并归还消费信用

use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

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
    reassembly: Arc<Semaphore>,
    reservation: Option<OwnedSemaphorePermit>,
}

impl StreamReceiver {
    fn append(&mut self, fragment: Fragment) -> Result<Option<Vec<u8>>, RpcError> {
        let Fragment { payload, more } = fragment;
        if self.partial.is_empty() {
            if !more {
                return Ok(Some(payload));
            }
            self.reserve(payload.capacity())?;
            self.partial = payload;
            return Ok(None);
        }
        let required = self.partial.len() + payload.len();
        if required > self.partial.capacity() {
            // 尽可能按倍数扩容，剩余额度不足时只要能容纳当前分片即可
            let capacity = if more {
                let current = self.partial.capacity();
                (current * 2)
                    .min(MAX_STREAM_EVENT_BYTES)
                    .min(current + self.reassembly.available_permits())
                    .max(required)
            } else {
                required
            };
            self.reserve(capacity - self.partial.capacity())?;
            self.partial
                .try_reserve_exact(capacity - self.partial.len())
                .map_err(|_| RpcError::Capacity)?;
        }
        self.partial.extend_from_slice(&payload);
        if more {
            Ok(None)
        } else {
            self.reservation.take();
            Ok(Some(std::mem::take(&mut self.partial)))
        }
    }

    // 部分事件已经持有额度，彼此等待扩容会死锁，只撤销无法继续重组的调用
    fn reserve(&mut self, bytes: usize) -> Result<(), RpcError> {
        let extra = self
            .reassembly
            .clone()
            .try_acquire_many_owned(bytes as u32)
            .map_err(|_| RpcError::Overloaded)?;
        match &mut self.reservation {
            Some(held) => held.merge(extra),
            None => self.reservation = Some(extra),
        }
        Ok(())
    }
}

impl StreamIngress {
    pub fn new(bytes: u32, frames: u32, reassembly: Arc<Semaphore>) -> (Self, StreamReceiver) {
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
                reassembly,
                reservation: None,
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
    pub(in crate::rpc) trace: Option<super::super::trace::StreamTrace>,
    pub(in crate::rpc) receiver: Option<StreamReceiver>,
    pub(crate) deadline: CallDeadline,
    pub(crate) id: u64,
    pub(crate) shared: Arc<Shared>,
    pub(crate) _slot: Arc<OwnedSemaphorePermit>,
    pub(crate) _session: Arc<RpcSession>,
}

impl RpcStream {
    pub(crate) fn span(&self) -> Option<&crate::rpc::Span> {
        self.trace
            .as_ref()
            .map(super::super::trace::StreamTrace::span)
    }

    /// 每次只交付一个完整事件，等待后续分片时可安全取消本次读取
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>, RpcError> {
        let result = self.read_event().await;
        if let Some(trace) = &mut self.trace {
            if let Ok(Some(event)) = &result {
                trace.delivered(event.len());
            } else if let Some(trace) = self.trace.take() {
                trace.finish(result.as_ref().err());
            }
        }
        result
    }

    async fn read_event(&mut self) -> Result<Option<Vec<u8>>, RpcError> {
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
        if let Some(trace) = self.trace.take() {
            trace.finish(Some(&RpcError::Cancelled));
        }
    }
}
