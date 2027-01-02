//! 基准专用 SDK 子进程，仅响应模拟数据与真实中间件请求

use std::{
    pin::Pin,
    task::{Context, Poll},
};

use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::middleware::HANDLE_METHOD,
    client::{
        CallFuture, CallReply, MiddlewareOutput, PluginCall, PluginHandler, PluginSession,
        PullResponseFuture, PullResponseStream, RequestCall, ResponseStream, SessionConfig,
    },
};
use serde_json::json;
use tokio::{
    io::{AsyncRead, ReadBuf, Stdin},
    sync::watch,
};

use super::{FRAME_SIZE, FRAMES, MIB};

pub(super) async fn run() -> anyhow::Result<()> {
    let (sent, _) = watch::channel(());
    let reader = Progress {
        stdin: tokio::io::stdin(),
        sent: sent.clone(),
        bytes: 0,
    };
    let session =
        PluginSession::accept(reader, tokio::io::stdout(), SessionConfig::default()).await?;
    session.run(Handler(sent)).await?;
    Ok(())
}

// 转发原始 stdin，不拆帧、不插入延时。仅在挂起流存在时报告读取进度
struct Progress {
    stdin: Stdin,
    sent: watch::Sender<()>,
    bytes: usize,
}

impl AsyncRead for Progress {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.stdin).poll_read(cx, buf);
        let read = buf.filled().len() - before;
        if self.sent.receiver_count() == 0 {
            self.bytes = 0;
        } else if self.bytes < MIB {
            self.bytes += read;
            // 每批只通知一次，避免每次读取都唤醒 100 条流
            if self.bytes >= MIB {
                self.sent.send_replace(());
            }
        }
        result
    }
}

struct Handler(watch::Sender<()>);

impl PluginHandler for Handler {
    fn call(&self, call: PluginCall) -> CallFuture<'_> {
        Box::pin(async move {
            match call.method.as_str() {
                "probe" => Ok(CallReply::unary(
                    json!({"pid":std::process::id(),"streams":self.0.receiver_count()}),
                    Vec::new(),
                )),
                "receive" => Ok(CallReply::unary(json!(call.payload.len()), Vec::new())),
                "park" | "flow" => {
                    let frames = Frames {
                        reader: self.0.subscribe(),
                        park: call.method == "park",
                        sequence: 0,
                    };
                    Ok(CallReply::stream(
                        json!({}),
                        Vec::new(),
                        ResponseStream::pull(Box::new(frames)),
                    ))
                }
                HANDLE_METHOD => {
                    let call = RequestCall::try_from(call)?;
                    let expected = if call.request.head.body_omitted {
                        0
                    } else {
                        8 * MIB
                    };
                    if call.request.body.len() != expected {
                        return Err(PluginFault::new(
                            ErrorCode::InvalidInput,
                            "middleware body mismatch",
                        ));
                    }
                    call.next.run(call.request).await?.encode()
                }
                _ => Err(PluginFault::new(
                    ErrorCode::Unsupported,
                    "unexpected method",
                )),
            }
        })
    }
}

struct Frames {
    reader: watch::Receiver<()>,
    park: bool,
    sequence: u8,
}

impl PullResponseStream for Frames {
    fn next(&mut self) -> PullResponseFuture<'_> {
        Box::pin(async move {
            if self.sequence == 0 {
                self.reader.changed().await.ok()?;
            } else if self.park {
                return std::future::pending().await;
            } else if self.sequence == FRAMES {
                return None;
            }
            self.sequence += 1;
            Some(Ok(vec![
                self.sequence;
                if self.park { 1 } else { FRAME_SIZE }
            ]))
        })
    }
}
