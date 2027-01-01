//! 写泵积压时的跨调用优先级、同一父调用顺序与队列上限

use super::*;
use gateway_plugin_sdk::client::{PullResponseFuture, PullResponseStream};
use tokio::{io::AsyncReadExt, sync::Notify};

struct Handler(Arc<Notify>);

impl PluginHandler for Handler {
    fn call(&self, call: PluginCall) -> CallFuture<'_> {
        Box::pin(async move {
            if call.method == "paused_stream" {
                return Ok(CallReply::stream(
                    json!({}),
                    Vec::new(),
                    ResponseStream::pull(Box::new(PausedStream {
                        ready: self.0.clone(),
                        sent: false,
                    })),
                ));
            }
            // 单线程执行器中，宿主收到通知时本轮处理器已轮询完毕
            self.0.notify_one();
            if call.method == "drop_callback" {
                // 只发起一次回调，立即丢弃等待器，触发回调消费确认
                tokio::select! {
                    biased;
                    _ = call.host.call("host.log", json!({}), Vec::new()) => panic!("unexpected reply"),
                    () = std::future::ready(()) => {}
                }
                return Ok(CallReply::unary(json!({}), Vec::new()));
            }
            TestHandler::default().call(call).await
        })
    }

    fn quiesce(&self) {
        self.0.notify_one();
    }
}

struct PausedStream {
    ready: Arc<Notify>,
    sent: bool,
}

impl PullResponseStream for PausedStream {
    fn next(&mut self) -> PullResponseFuture<'_> {
        Box::pin(async {
            if self.sent {
                // 拉取第二个事件时，第一帧已经完成入队
                self.ready.notify_one();
                return pending().await;
            }
            self.sent = true;
            Some(Ok(vec![1]))
        })
    }
}

async fn wait(ready: &Notify) {
    tokio::time::timeout(Duration::from_secs(1), ready.notified())
        .await
        .expect("handler did not advance");
}

async fn block_writer(host: &mut HostPeer, ready: &Notify) -> u8 {
    send_call(host, 1, "echo", json!({}), vec![1; 4096]).await;
    wait(ready).await;
    // 取出首字节，确认写泵已被容量远小于本帧的管道阻塞
    host.reader.read_u8().await.unwrap()
}

async fn unblock_writer(host: &mut HostPeer, prefix: u8) {
    let mut reader = std::io::Cursor::new([prefix]).chain(&mut host.reader);
    let frame = read_frame(&mut reader).await.unwrap();
    assert!(matches!(frame.message, Message::Result { id: 1, .. }));
    assert_eq!(frame.payload, vec![1; 4096]);
}

async fn wire(host: &mut HostPeer) -> Message {
    tokio::time::timeout(Duration::from_secs(1), read_frame(&mut host.reader))
        .await
        .unwrap()
        .unwrap()
        .message
}

#[tokio::test]
async fn cancellation_never_outruns_its_stream_or_callback() {
    let ready = Arc::new(Notify::new());
    let (mut host, task) = start_session_with_capacity(Handler(ready.clone()), 128).await;
    let prefix = block_writer(&mut host, &ready).await;
    send_call(&mut host, 3, "paused_stream", json!({}), Vec::new()).await;
    send_control(
        &mut host,
        Message::Credit {
            id: 3,
            bytes: 1,
            frames: 1,
        },
    )
    .await;
    wait(&ready).await;
    send_control(&mut host, Message::Cancel { id: 3 }).await;
    send_call(&mut host, 5, "callback", json!({}), Vec::new()).await;
    wait(&ready).await;
    send_control(&mut host, Message::Cancel { id: 5 }).await;
    send_call(&mut host, 7, "drop_callback", json!({}), Vec::new()).await;
    wait(&ready).await;
    send_control(&mut host, Message::Cancel { id: 1 }).await;
    send_control(&mut host, Message::Quiesce).await;
    wait(&ready).await;
    unblock_writer(&mut host, prefix).await;
    assert!(matches!(
        wire(&mut host).await,
        Message::Cancelled { id: 1 }
    ));
    assert!(matches!(
        wire(&mut host).await,
        Message::Result { id: 3, .. }
    ));
    assert!(matches!(
        wire(&mut host).await,
        Message::Stream {
            id: 3,
            sequence: 0,
            ..
        }
    ));
    assert!(matches!(
        wire(&mut host).await,
        Message::Cancelled { id: 3 }
    ));
    let Message::Callback {
        id: first,
        parent_id: 5,
        ..
    } = wire(&mut host).await
    else {
        panic!("expected the first callback");
    };
    assert!(matches!(
        wire(&mut host).await,
        Message::Suspend { id: 5, .. }
    ));
    assert!(matches!(
        wire(&mut host).await,
        Message::Cancelled { id: 5 }
    ));
    let Message::Callback {
        id: second,
        parent_id: 7,
        ..
    } = wire(&mut host).await
    else {
        panic!("expected the second callback");
    };
    assert!(second > first);
    assert!(
        matches!(wire(&mut host).await, Message::CallbackConsumed { id, parent_id: 7 } if id == second)
    );
    assert!(matches!(
        wire(&mut host).await,
        Message::Result { id: 7, .. }
    ));
    shutdown(&mut host, task).await;
}

#[tokio::test]
async fn independent_suspensions_yield_to_the_oldest_result_after_eight_bypasses() {
    let ready = Arc::new(Notify::new());
    let (mut host, task) =
        start_configured_session(Handler(ready.clone()), 128, SessionConfig::default()).await;
    let prefix = block_writer(&mut host, &ready).await;
    send_call(&mut host, 3, "echo", json!({}), Vec::new()).await;
    wait(&ready).await;
    for id in (5..=21).step_by(2) {
        send_call(&mut host, id, "pending", json!({}), Vec::new()).await;
        wait(&ready).await;
    }
    unblock_writer(&mut host, prefix).await;
    for expected in (5..=19).step_by(2) {
        assert!(matches!(wire(&mut host).await, Message::Suspend { id, .. } if id == expected));
    }
    assert!(matches!(
        wire(&mut host).await,
        Message::Result { id: 3, .. }
    ));
    assert!(matches!(
        wire(&mut host).await,
        Message::Suspend { id: 21, .. }
    ));
    shutdown(&mut host, task).await;
}

#[tokio::test]
async fn prefetched_frames_do_not_increase_queue_capacity() {
    let ready = Arc::new(Notify::new());
    let (mut host, task) = start_configured_session(
        Handler(ready.clone()),
        128,
        SessionConfig {
            maximum_calls: 1,
            maximum_callbacks: 1,
            ..SessionConfig::default()
        },
    )
    .await;
    let prefix = block_writer(&mut host, &ready).await;
    send_call(&mut host, 3, "echo", json!({}), vec![3; 4096]).await;
    wait(&ready).await;
    // 两个数据名额和十一个预留名额，第二次写阻塞后仍有十二帧等待
    for _ in 0..12 {
        send_control(&mut host, Message::Cancel { id: 3 }).await;
    }
    send_control(&mut host, Message::Quiesce).await;
    wait(&ready).await;
    unblock_writer(&mut host, prefix).await;
    host.reader.read_u8().await.unwrap();
    send_control(&mut host, Message::Cancel { id: 3 }).await;
    send_control(&mut host, Message::Cancel { id: 3 }).await;
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap(),
        Err(SessionError::Capacity)
    ));
}
