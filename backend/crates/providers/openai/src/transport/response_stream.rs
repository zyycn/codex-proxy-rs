//! Responses 上游分帧结果与原始字节共同交付，旁路消费者仍可只读取字节

use std::{
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use futures::{Stream, StreamExt};
use gateway_protocol::openai::sse::SseFrame;
use serde_json::Value;
use tungstenite::Utf8Bytes;

pub(crate) enum ResponseChunk {
    Http(Bytes, Vec<SseFrame>),
    // EOF 前未分隔的最后一帧不算新到达的数据块
    HttpEnd(Vec<SseFrame>),
    WebSocket(Utf8Bytes, Option<Value>),
}

impl ResponseChunk {
    // 限制慢客户端积压时附带的 JSON 树，大帧仍只排队原文
    const MAX_QUEUED_JSON_BYTES: usize = 16 * 1024;

    pub(super) fn websocket(raw: Utf8Bytes, parsed: Option<Value>) -> Self {
        let keep = raw.len() <= Self::MAX_QUEUED_JSON_BYTES;
        Self::WebSocket(raw, if keep { parsed } else { None })
    }

    pub(super) fn restore_large_json(&mut self) {
        if let Self::WebSocket(raw, parsed) = self
            && raw.len() > Self::MAX_QUEUED_JSON_BYTES
            && parsed.is_none()
        {
            *parsed = serde_json::from_str(raw).ok();
        }
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        match self {
            Self::Http(bytes, _) => bytes,
            Self::WebSocket(text, _) => text.as_bytes(),
            Self::HttpEnd(_) => &[],
        }
    }
}

type Chunks<E> = Pin<Box<dyn Stream<Item = Result<ResponseChunk, E>> + Send>>;

/// Responses 原始字节流，Provider 可同时取得传输层已解析的帧
pub struct ResponseStream<E>(Chunks<E>);

impl<E> ResponseStream<E> {
    pub(super) fn new(
        stream: impl Stream<Item = Result<ResponseChunk, E>> + Send + 'static,
    ) -> Self {
        Self(Box::pin(stream))
    }

    pub(crate) async fn next_chunk(&mut self) -> Option<Result<ResponseChunk, E>> {
        self.0.next().await
    }

    pub(super) fn into_chunks(self) -> Chunks<E> {
        self.0
    }
}

impl<E> Stream for ResponseStream<E> {
    type Item = Result<Bytes, E>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.as_mut().poll_next(cx).map(|item| match item {
            Some(Ok(ResponseChunk::Http(bytes, _))) => Some(Ok(bytes)),
            Some(Ok(ResponseChunk::WebSocket(raw, _))) => Some(Ok(raw.into())),
            Some(Err(error)) => Some(Err(error)),
            Some(Ok(ResponseChunk::HttpEnd(_))) | None => None,
        })
    }
}
