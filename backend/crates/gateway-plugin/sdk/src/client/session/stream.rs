//! 插件响应流的有界生产、拉取、事件校验与传输分片

use std::{collections::VecDeque, future::Future, num::NonZeroUsize, pin::Pin};

use bytes::Bytes;
use tokio::sync::mpsc;

use crate::{ErrorCode, MAX_STREAM_EVENT_BYTES, PluginFault};

use super::SessionError;

enum StreamSource {
    Buffered(VecDeque<Vec<u8>>),
    Channel(mpsc::Receiver<Result<Vec<u8>, PluginFault>>),
    Pull(Box<dyn PullResponseStream>),
}

pub type PullResponseFuture<'a> =
    Pin<Box<dyn Future<Output = Option<Result<Vec<u8>, PluginFault>>> + Send + 'a>>;

pub trait PullResponseStream: Send {
    fn next(&mut self) -> PullResponseFuture<'_>;
}

/// SDK 管理 sequence、Credit 和终态的响应流
pub struct ResponseStream {
    source: StreamSource,
    declared_capacity: usize,
}

impl ResponseStream {
    /// 每个元素是一个完整事件，SDK 在发送 `Result` 前预检全部事件
    #[must_use]
    pub fn from_chunks(chunks: Vec<Vec<u8>>) -> Self {
        let declared_capacity = chunks.len().max(1);
        Self {
            source: StreamSource::Buffered(chunks.into()),
            declared_capacity,
        }
    }

    /// 创建由生产者驱动的有界流队列
    #[must_use]
    pub fn channel(capacity: NonZeroUsize) -> (StreamSender, Self) {
        let (sender, receiver) = mpsc::channel(capacity.get());
        (
            StreamSender { sender },
            Self {
                source: StreamSource::Channel(receiver),
                declared_capacity: capacity.get(),
            },
        )
    }

    /// 按消费进度拉取下一帧；返回 None 表示完成，丢弃流会丢弃生产者
    pub fn pull(source: Box<dyn PullResponseStream>) -> Self {
        Self {
            source: StreamSource::Pull(source),
            declared_capacity: 1,
        }
    }

    pub(super) fn validate_buffered(&self, maximum_chunks: usize) -> Result<(), PluginFault> {
        if self.declared_capacity > maximum_chunks {
            return Err(capacity_fault(
                "response stream exceeds the local queue limit",
            ));
        }
        if let StreamSource::Buffered(chunks) = &self.source {
            for chunk in chunks {
                validate_stream_event(chunk)?;
            }
        }
        Ok(())
    }

    pub(crate) async fn next(&mut self) -> Option<Result<Vec<u8>, PluginFault>> {
        match &mut self.source {
            StreamSource::Buffered(chunks) => chunks.pop_front().map(Ok),
            StreamSource::Channel(receiver) => receiver.recv().await,
            StreamSource::Pull(source) => source.next().await,
        }
    }
}

/// 动态响应流的有界生产端；最后一个 sender 被释放表示成功终态
#[derive(Clone)]
pub struct StreamSender {
    sender: mpsc::Sender<Result<Vec<u8>, PluginFault>>,
}

impl StreamSender {
    /// 排队一个完整事件，传输分片和流控由会话完成
    pub async fn send(&self, payload: Vec<u8>) -> Result<(), SessionError> {
        self.sender
            .send(Ok(payload))
            .await
            .map_err(|_| SessionError::Closed)
    }

    /// 以业务错误结束动态流
    pub async fn fail(&self, fault: PluginFault) -> Result<(), SessionError> {
        self.sender
            .send(Err(fault))
            .await
            .map_err(|_| SessionError::Closed)
    }
}

pub(super) fn validate_stream_event(payload: &[u8]) -> Result<(), PluginFault> {
    if payload.is_empty() {
        return Err(PluginFault::new(
            ErrorCode::InvalidInput,
            "stream events must not be empty",
        ));
    }
    if payload.len() > MAX_STREAM_EVENT_BYTES {
        return Err(PluginFault::new(
            ErrorCode::Capacity,
            format!(
                "response event has {} bytes, limit is {MAX_STREAM_EVENT_BYTES}",
                payload.len()
            ),
        ));
    }
    Ok(())
}

/// 所有分片共享同一份事件正文，最后一片沿用剩余的字节范围
pub(super) fn fragments(event: Vec<u8>, limit: usize) -> impl Iterator<Item = (Bytes, bool)> {
    let mut remaining = Bytes::from(event);
    std::iter::from_fn(move || {
        if remaining.is_empty() {
            return None;
        }
        let fragment = remaining.split_to(remaining.len().min(limit));
        Some((fragment, !remaining.is_empty()))
    })
}

fn capacity_fault(message: &'static str) -> PluginFault {
    PluginFault::new(ErrorCode::Capacity, message)
}
