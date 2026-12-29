//! 受管连接的单一读取者，负责控制帧、空闲保活与有界消息交付

use std::{sync::Arc, time::Duration};

use futures::{FutureExt as _, SinkExt as _, StreamExt as _, stream::SplitStream};
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, watch},
    task::JoinHandle,
    time::{Instant, MissedTickBehavior, interval_at, sleep_until, timeout},
};
use tokio_tungstenite::tungstenite::{Error, Message, error::CapacityError};

use super::{
    HttpError, HttpErrorKind, MAX_FRAME_BYTES, MAX_MESSAGE_BYTES, Socket, WebSocketMessage, Writer,
};

const PING_INTERVAL: Duration = Duration::from_secs(25);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_QUEUE_MESSAGES: usize = 1024;
const QUEUE_WAIT: Duration = Duration::from_secs(1);

struct Queued {
    message: WebSocketMessage,
    _bytes: OwnedSemaphorePermit,
}

pub(super) struct Receiver {
    messages: mpsc::Receiver<Queued>,
    task: Option<JoinHandle<Result<(), HttpError>>>,
}

impl Receiver {
    pub(super) async fn read(&mut self) -> Result<Option<WebSocketMessage>, HttpError> {
        if let Some(queued) = self.messages.recv().await {
            return Ok(Some(queued.message));
        }
        // 队列已满时也必须在最后一条有效消息之后交付失败原因
        self.finish().await?;
        Ok(None)
    }

    pub(super) async fn close(&mut self) {
        let _ = self.finish().await;
        while self.messages.try_recv().is_ok() {}
    }

    async fn finish(&mut self) -> Result<(), HttpError> {
        let Some(task) = self.task.as_mut() else {
            return Ok(());
        };
        let result = task.await;
        self.task = None;
        result.map_err(|_| HttpError::sent("WebSocket receive"))?
    }
}

pub(super) fn start(
    socket: Socket,
    permit: OwnedSemaphorePermit,
) -> (Writer, Receiver, watch::Sender<bool>) {
    let (sink, source) = socket.split();
    let writer = Arc::new(Mutex::new(Some(sink)));
    let (closed, mut stop) = watch::channel(false);
    let (tx, messages) = mpsc::channel(MAX_QUEUE_MESSAGES);
    let sender = closed.clone();
    let shared = Arc::clone(&writer);
    let task = tokio::spawn(async move {
        let result = tokio::select! {
            biased;
            _ = stop.changed() => Ok(()),
            result = receive(source, &shared, &sender, tx) => result,
        };
        sender.send_replace(true);
        shared.lock().await.take();
        drop(permit);
        result
    });
    (
        writer,
        Receiver {
            messages,
            task: Some(task),
        },
        closed,
    )
}

async fn receive(
    mut source: SplitStream<Socket>,
    writer: &Writer,
    closed: &watch::Sender<bool>,
    tx: mpsc::Sender<Queued>,
) -> Result<(), HttpError> {
    let budget = Arc::new(Semaphore::new(MAX_MESSAGE_BYTES));
    let mut ping = interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut sequence = 0_u64;
    let mut awaiting_pong = false;
    let mut deadline = Instant::now();
    loop {
        let frame = tokio::select! {
            biased;
            _ = sleep_until(deadline), if awaiting_pong => {
                return Err(HttpError::sent("WebSocket pong deadline").with_kind(HttpErrorKind::Timeout));
            }
            _ = ping.tick(), if !awaiting_pong => {
                // 慢速上传由业务发送期限约束，等待写锁不算心跳失败
                let Ok(mut lock) = writer.try_lock() else { continue };
                let Some(sink) = lock.as_mut() else { return Ok(()) };
                sequence = sequence.wrapping_add(1);
                let ping = Message::Ping(sequence.to_be_bytes().to_vec().into());
                timeout(HEARTBEAT_TIMEOUT, sink.send(ping)).await
                    .map_err(|_| HttpError::sent("WebSocket heartbeat deadline").with_kind(HttpErrorKind::Timeout))?
                    .map_err(|_| HttpError::sent("WebSocket heartbeat"))?;
                deadline = Instant::now() + HEARTBEAT_TIMEOUT;
                awaiting_pong = true;
                continue;
            }
            frame = source.next() => frame,
        };
        let Some(frame) = frame else {
            return Ok(());
        };
        let message = frame.map_err(receive_error)?;
        let size = message.len();
        let message = match message {
            Message::Text(text) => WebSocketMessage::Text(text.to_string()),
            Message::Binary(bytes) => WebSocketMessage::Binary(bytes),
            // tungstenite 在下一次读取或正在进行的 flush 中刷出 Pong
            Message::Ping(_) => continue,
            Message::Pong(bytes) => {
                if bytes.as_ref() == sequence.to_be_bytes() {
                    awaiting_pong = false;
                }
                continue;
            }
            Message::Close(_) => {
                closed.send_replace(true);
                // 对端已关闭，尽力发出库排队的回复，不等待在途业务写入
                if let Ok(mut lock) = writer.try_lock()
                    && let Some(sink) = lock.as_mut()
                {
                    let _ = sink.flush().now_or_never();
                }
                return Ok(());
            }
            Message::Frame(_) => return Err(HttpError::sent("WebSocket frame")),
        };
        if let Ok(slot) = tx.try_reserve()
            && let Ok(bytes) = Arc::clone(&budget).try_acquire_many_owned(size as u32)
        {
            slot.send(Queued {
                message,
                _bytes: bytes,
            });
            continue;
        }
        // 插件跨进程逐条拉取，短时积压时暂停读网，保留当前消息和原队列上限
        let start = Instant::now();
        timeout(QUEUE_WAIT, async {
            let slot = tx.reserve().await.map_err(|_| queue_full())?;
            let bytes = Arc::clone(&budget)
                .acquire_many_owned(size as u32)
                .await
                .map_err(|_| queue_full())?;
            slot.send(Queued {
                message,
                _bytes: bytes,
            });
            Ok(())
        })
        .await
        .map_err(|_| queue_full())??;
        // 等本地队列期间无法读到对端回复
        if awaiting_pong {
            deadline += start.elapsed();
        }
    }
}

fn queue_full() -> HttpError {
    HttpError::sent("websocket_queue_full").with_kind(HttpErrorKind::Capacity)
}

fn receive_error(error: Error) -> HttpError {
    if let Error::Capacity(CapacityError::MessageTooLong { size, max_size }) = error {
        let reason = if max_size == MAX_FRAME_BYTES {
            "websocket_frame_too_large"
        } else {
            "websocket_message_too_large"
        };
        return HttpError::sent(reason)
            .with_kind(HttpErrorKind::Capacity)
            .with_size_limit(size, max_size);
    }
    HttpError::sent("WebSocket receive")
}
