//! 动态端点只转发 WebSocket 消息。插件负责解释内容，Core 负责交付屏障和结算。

use std::{sync::Arc, time::Duration};

use axum::{
    extract::{
        WebSocketUpgrade,
        ws::{CloseFrame, Message, Utf8Bytes, WebSocket, close_code},
    },
    http::{Extensions, StatusCode},
    response::Response,
};
use bytes::{Bytes, BytesMut};
use futures::{
    SinkExt as _, StreamExt as _,
    stream::{BoxStream, SplitSink, SplitStream, unfold},
};
use gateway_core::{
    engine::middleware::MiddlewareError,
    event::ProviderEvent,
    lifecycle::{CancellationToken, ConnectionDraining, ConnectionGuard},
    operation::HttpUploadError,
};
use tokio::{sync::mpsc, time::timeout};

use crate::{
    data_plane::{
        middleware::{PendingExecution, StreamDelivery},
        service::DataPlaneService,
    },
    middleware::CallLifetime,
};

// 与 SDK EndpointChunk::MAX_BYTES 一致，封套预留 64 字节，内部类型位不计入净荷。
const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024 - 64;
const TEXT: u8 = 1;
const BINARY: u8 = 2;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) struct Input {
    messages: mpsc::Sender<Bytes>,
    cancellation: CancellationToken,
    draining: CancellationToken,
    _guard: Box<dyn ConnectionGuard>,
    _lifetime: Option<Arc<CallLifetime>>,
}

type Upload = BoxStream<'static, Result<Bytes, HttpUploadError>>;

pub(super) fn upload(
    service: &DataPlaneService,
    extensions: &Extensions,
) -> Result<(Upload, Input), ConnectionDraining> {
    let guard = service.try_register_connection()?;
    let lifecycle = service.lifecycle();
    let (messages, receiver) = mpsc::channel(1);
    let upload = unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|bytes| (Ok(bytes), receiver))
    });
    Ok((
        Box::pin(upload),
        Input {
            messages,
            cancellation: lifecycle.cancellation(),
            draining: lifecycle.draining(),
            _guard: guard,
            _lifetime: extensions.get::<Arc<CallLifetime>>().cloned(),
        },
    ))
}

pub(super) fn upgrade(ws: WebSocketUpgrade, input: Input, pending: PendingExecution) -> Response {
    let origin = crate::middleware::current();
    let cancellation = origin
        .as_ref()
        .map(|context| context.cancellation.clone())
        .unwrap_or_default();
    ws.max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| {
            crate::middleware::scope(origin, relay(socket, input, pending, cancellation))
        })
}

async fn relay(
    socket: WebSocket,
    input: Input,
    mut pending: PendingExecution,
    cancellation: CancellationToken,
) {
    let (mut writer, reader) = socket.split();
    // 上传与下行各自等待背压，不能因读到一条消息而中断正在推进的执行会话。
    let end = tokio::select! {
        biased;
        () = input.cancellation.cancelled() => None,
        () = cancellation.cancelled() => None,
        () = input.draining.cancelled() => Some(close_code::AWAY),
        code = receive(reader, input.messages) => code,
        result = send(&mut writer, &mut pending) => Some(if result.is_ok() {
            close_code::NORMAL
        } else {
            close_code::ERROR
        }),
    };
    // 只有完整消费并完成结算的会话能解除守卫，其他退出路径统一交还给 Core。
    if pending.is_finalized() {
        pending.disarm();
    } else {
        pending.cancel_and_finalize().await;
    }
    if let Some(code) = end {
        let close = Message::Close(Some(CloseFrame {
            code,
            reason: "".into(),
        }));
        let _ = timeout(CLOSE_TIMEOUT, writer.send(close)).await;
    } else {
        // 收到对端 Close 时 WebSocket 已经排入应答。
        let _ = timeout(CLOSE_TIMEOUT, writer.flush()).await;
    }
}

async fn receive(mut reader: SplitStream<WebSocket>, messages: mpsc::Sender<Bytes>) -> Option<u16> {
    while let Some(Ok(message)) = reader.next().await {
        let (kind, payload) = match message {
            Message::Text(text) => (TEXT, Bytes::from(text)),
            Message::Binary(bytes) => (BINARY, bytes),
            // 传输层自动应答 Ping，控制帧不进入插件。
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Close(_) => return None,
        };
        let mut data = BytesMut::with_capacity(1 + payload.len());
        data.extend_from_slice(&[kind]);
        data.extend_from_slice(&payload);
        if !matches!(
            timeout(WRITE_TIMEOUT, messages.send(data.freeze())).await,
            Ok(Ok(()))
        ) {
            return Some(close_code::ERROR);
        }
    }
    None
}

async fn send(
    writer: &mut SplitSink<WebSocket, Message>,
    pending: &mut PendingExecution,
) -> Result<(), MiddlewareError> {
    let session = pending.session_mut().ok_or(MiddlewareError::InvalidState)?;
    let status = StatusCode::SWITCHING_PROTOCOLS.as_u16();
    session.response_commit().record(Some(status));
    let mut delivery = StreamDelivery::Ready;
    let mut first = true;
    while let Some(batch) = delivery.next_batch(session).await? {
        let mut messages = Vec::new();
        for event in batch.into_provider_events() {
            if let Some((code, _)) = event.endpoint_head()
                && (!first || code != status)
            {
                return Err(MiddlewareError::InvalidState);
            }
            first = false;
            if let Some(message) = decode(event)? {
                messages.push(message);
            }
        }
        // 确认整个交付批次有效后再写首帧。Head 和 Complete 也可以构成无正文批次。
        delivery
            .commit_downstream(Some(session), Some(status))
            .await?;
        for message in messages {
            timeout(WRITE_TIMEOUT, writer.send(message))
                .await
                .map_err(|_| MiddlewareError::Fault)?
                .map_err(|_| MiddlewareError::Fault)?;
        }
    }
    session
        .is_finalized()
        .then_some(())
        .ok_or(MiddlewareError::InvalidState)
}

fn decode(event: ProviderEvent) -> Result<Option<Message>, MiddlewareError> {
    let Some(wire) = event.into_parts().1 else {
        return Ok(None);
    };
    if wire.protocol() != super::PROTOCOL {
        return Err(MiddlewareError::InvalidState);
    }
    let data = wire
        .into_raw_http_body()
        .ok_or(MiddlewareError::InvalidState)?;
    if data.len() > MAX_MESSAGE_BYTES + 1 {
        return Err(MiddlewareError::InvalidState);
    }
    let message = match data.first() {
        Some(&TEXT) => Message::Text(
            Utf8Bytes::try_from(data.slice(1..)).map_err(|_| MiddlewareError::InvalidState)?,
        ),
        Some(&BINARY) => Message::Binary(data.slice(1..)),
        _ => return Err(MiddlewareError::InvalidState),
    };
    Ok(Some(message))
}
