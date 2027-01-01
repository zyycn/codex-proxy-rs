//! 插件 RPC 帧的异步读写循环与入站消息分派

use std::sync::Arc;

use gateway_plugin_sdk::{
    ErrorCode, Frame, Message, PluginFault,
    client::{CallTransport, EncodedFrame, read_frame},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot},
};

use super::{CallbackHandler, RpcError, RpcReply, Shared};

pub(super) fn start<W, R>(
    writer: W,
    reader: R,
    data: mpsc::Receiver<super::writer::QueuedCall>,
    control: mpsc::Receiver<EncodedFrame>,
    transport: CallTransport,
    shared: Arc<Shared>,
    callbacks: Arc<dyn CallbackHandler>,
) where
    W: AsyncWrite + Unpin + Send + 'static,
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(super::writer::run(
        writer,
        data,
        control,
        transport,
        Arc::clone(&shared),
    ));
    tokio::spawn(read_loop(reader, shared, callbacks));
}

async fn read_loop<R: AsyncRead + Unpin>(
    mut reader: R,
    shared: Arc<Shared>,
    callbacks: Arc<dyn CallbackHandler>,
) {
    let mut stopped = shared.stopped.subscribe();
    let mut last_callback = 0;
    loop {
        if *stopped.borrow() {
            return;
        }
        let frame = read_frame(&mut reader);
        tokio::pin!(frame);
        let frame = loop {
            let changed = shared.cancellations_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let deadline = shared.cancellation_deadline();
            let expired = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                _ = stopped.changed() => return,
                // 读取与取消超时只有一个裁决者，已就绪的确认优先于超时
                frame = &mut frame => break frame,
                // 保留同一个读帧 future，期限变更不能丢弃已读取的半帧
                _ = &mut changed => {},
                () = expired => {
                    if shared.expire_cancellation() {
                        return;
                    }
                }
            }
        };
        let frame = match frame {
            Ok(frame) => frame,
            Err(source) => {
                shared.fail(RpcError::Closed(Some(
                    gateway_core::error::ErrorSource::new(source),
                )));
                return;
            }
        };
        let result = match frame.message {
            Message::Suspend { id, epoch } if frame.payload.is_empty() => shared.suspend(id, epoch),
            Message::Resume { id, epoch } if frame.payload.is_empty() => {
                shared.request_resume(id, epoch)
            }
            Message::CallbackConsumed { id, parent_id } if frame.payload.is_empty() => {
                shared.consume_callback(parent_id, id)
            }
            Message::Cancelled { id } if frame.payload.is_empty() => {
                shared.acknowledge_cancellation(id)
            }
            Message::Stream { id, sequence, more } => {
                shared.stream_chunk(id, sequence, more, frame.payload)
            }
            Message::End { id, error } if frame.payload.is_empty() => shared.stream_end(id, error),
            Message::Result { id, result } => shared.finish(
                id,
                Ok(RpcReply {
                    result,
                    payload: frame.payload,
                }),
            ),
            Message::Error { id, error } if frame.payload.is_empty() => {
                shared.finish(id, Err(RpcError::Remote(error)))
            }
            Message::Callback {
                id,
                parent_id,
                method,
                params,
            } => {
                if id == 0 || id % 2 != 0 || id <= last_callback {
                    Err(RpcError::Protocol(None))
                } else if let Some((context, meter)) = shared.callback_context(parent_id) {
                    last_callback = id;
                    if let Some(permit) = shared.try_callback_slot() {
                        let handler = Arc::clone(&callbacks);
                        let response = Arc::clone(&shared);
                        let (ready, started) = oneshot::channel::<String>();
                        let task_permit = Arc::clone(&permit);
                        let task = tokio::spawn(async move {
                            // 登记项负责等消费确认；任务侧须在回调 future 析构后才归还名额
                            let _permit = task_permit;
                            // 先把任务归属登记到父调用，再允许执行宿主操作
                            let Ok(method) = started.await else {
                                return;
                            };
                            let result = {
                                let _guard = meter.map(|meter| meter.enter(&method));
                                handler.call(context, method, params, frame.payload).await
                            };
                            let reply = match result {
                                Ok(reply) => Frame {
                                    message: Message::Result {
                                        id,
                                        result: reply.result,
                                    },
                                    payload: reply.payload,
                                },
                                Err(error) => {
                                    // 错误详情降级由帧编码器统一处理，保留原始拒绝和发送事实
                                    response
                                        .send_control(Frame::control(Message::Error { id, error }));
                                    return;
                                }
                            };
                            // 正常返回值的编码错误只能结束该调用，不能关闭共享写通道
                            match EncodedFrame::new(reply) {
                                Ok(reply) => response.send_encoded_control(reply),
                                Err(_) => response.send_control(Frame::control(Message::Error {
                                    id,
                                    error: PluginFault::new(
                                        ErrorCode::Fault,
                                        "host callback response cannot be encoded",
                                    ),
                                })),
                            }
                        });
                        if shared.track_callback(
                            parent_id,
                            id,
                            &method,
                            task.abort_handle(),
                            permit,
                        ) {
                            let _ = ready.send(method);
                        }
                    } else {
                        shared.send_control(Frame::control(Message::Error {
                            id,
                            error: PluginFault::new(
                                ErrorCode::Capacity,
                                "callback capacity is exhausted",
                            ),
                        }));
                    }
                    Ok(())
                } else if shared.is_cancelling(parent_id) {
                    last_callback = id;
                    shared.send_control(Frame::control(Message::Error {
                        id,
                        error: PluginFault::new(ErrorCode::Cancelled, "parent call was cancelled"),
                    }));
                    Ok(())
                } else {
                    Err(RpcError::Protocol(None))
                }
            }
            _ => Err(RpcError::Protocol(None)),
        };
        if let Err(error) = result {
            shared.fail(error);
            return;
        }
    }
}
