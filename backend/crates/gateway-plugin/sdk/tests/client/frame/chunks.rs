//! 宿主 Call 分片协商、交错收发与非法续片拒绝

use std::{process::Command, time::Duration};

use gateway_plugin_sdk::{
    Frame, FrameError, Handshake, Message, PROTOCOL_VERSION,
    client::{
        CallFuture, CallReply, CallTransport, CallWriter, EncodedFrame, FrameBudget, PluginCall,
        PluginHandler, PluginSession, SessionError, read_frame, write_frame,
    },
};
use serde_json::json;
use tokio::{io::AsyncWriteExt as _, task::JoinHandle};

use super::super::session::{HostPeer, context, receive, send_control, shutdown};

const CHUNK: usize = 16 * 1024;

fn transport() -> CallTransport {
    CallTransport::new(CHUNK).unwrap()
}

fn call(id: u64, bytes: usize) -> Frame {
    Frame {
        message: Message::Call {
            id,
            method: "echo".into(),
            context: context(id, Duration::from_secs(1)),
            params: json!({"id": id}),
        },
        payload: (0..bytes).map(|n| (n % 251) as u8).collect(),
    }
}

fn writer(id: u64, bytes: usize) -> CallWriter {
    CallWriter::new(EncodedFrame::new(call(id, bytes)).unwrap())
}

#[tokio::test]
async fn ready_falls_back_without_ack_and_rejects_unrequested_sizes() {
    let ready = Frame::control(Message::Ready {
        protocol_version: PROTOCOL_VERSION,
        incarnation: "test".into(),
        call_budgets: Default::default(),
    });
    for size in [0, CHUNK, 65536, 131072, 262144] {
        assert_eq!(CallTransport::new(size).unwrap().chunk_bytes(), size);
    }
    assert!(CallTransport::new(CHUNK + 1).is_none());
    for (offer, ack, expected) in [
        (CHUNK, None, Some(0)),
        (CHUNK, Some(CHUNK), Some(CHUNK)),
        (0, Some(CHUNK), None),
        (CHUNK, Some(65536), None),
        (CHUNK, Some(0), None),
    ] {
        let mut wire = Vec::new();
        if let Some(size) = ack {
            wire.extend_from_slice(b"CMX1");
            wire.extend_from_slice(&(size as u32).to_be_bytes());
        }
        write_frame(&mut wire, &ready).await.unwrap();
        let mut reader = wire.as_slice();
        let result = CallTransport::new(offer)
            .unwrap()
            .read_ready(&mut reader)
            .await;
        if let Some(bytes) = expected {
            let (frame, negotiated) = result.unwrap();
            assert_eq!(frame, ready);
            assert_eq!(negotiated.chunk_bytes(), bytes);
            assert!(reader.is_empty());
        } else {
            assert!(matches!(result, Err(FrameError::Length)));
        }
    }
}

#[tokio::test]
async fn writer_chunks_only_call_bodies_and_preserves_unnegotiated_frames() {
    for (size, mode) in [(CHUNK, transport()), (CHUNK + 1, CallTransport::default())] {
        let mut wire = Vec::new();
        assert!(writer(1, size).write_next(&mut wire, mode).await.unwrap());
        assert_eq!(
            read_frame(&mut wire.as_slice()).await.unwrap(),
            call(1, size)
        );
    }
    let mut wire = Vec::new();
    let mut call = writer(3, CHUNK * 2 + 1);
    let mut plain = Vec::new();
    call.frame().write(&mut plain).await.unwrap();
    assert!(!call.write_next(&mut wire, transport()).await.unwrap());
    assert_eq!(wire, plain[..plain.len() - CHUNK - 1]);
    for size in [CHUNK, 1] {
        let offset = plain.len() - if size == CHUNK { CHUNK + 1 } else { 1 };
        wire.clear();
        assert_eq!(
            call.write_next(&mut wire, transport()).await.unwrap(),
            size == 1
        );
        assert_eq!(wire[..4], [0; 4]);
        assert_eq!(wire[4..12], 3u64.to_be_bytes());
        assert_eq!(wire[12..], plain[offset..offset + size]);
    }
    let control = EncodedFrame::new(Frame::control(Message::Cancel { id: 3 })).unwrap();
    wire.clear();
    assert!(matches!(
        CallWriter::new(control)
            .write_next(&mut wire, transport())
            .await,
        Err(FrameError::Length)
    ));
    assert!(wire.is_empty());
}

struct Echo;

impl PluginHandler for Echo {
    fn call(&self, call: PluginCall) -> CallFuture<'_> {
        Box::pin(async move { Ok(CallReply::unary(call.params, call.payload)) })
    }
}

async fn session() -> (HostPeer, JoinHandle<Result<(), SessionError>>) {
    let (host, plugin) = tokio::io::duplex(CHUNK * 4);
    let (reader, writer) = tokio::io::split(plugin);
    let task = tokio::spawn(async move {
        PluginSession::accept(reader, writer, Default::default())
            .await?
            .run(Echo)
            .await
    });
    let (reader, writer) = tokio::io::split(host);
    let mut host = HostPeer { reader, writer };
    let ctx = context(1, Duration::from_secs(1));
    let handshake = Handshake {
        protocol_version: PROTOCOL_VERSION,
        artifact_sha256: "a".repeat(64),
        plugin_id: "test.example".into(),
        instance_id: ctx.instance_id,
        generation: ctx.generation,
        incarnation: ctx.incarnation,
        configuration: json!({}),
        contributes: Default::default(),
    };
    send_control(&mut host, Message::Hello { handshake }).await;
    let (reply, mode) = transport().read_ready(&mut host.reader).await.unwrap();
    assert_eq!(mode, transport());
    assert!(matches!(reply.message, Message::Ready { .. }));
    (host, task)
}

async fn interleaved_calls() {
    let (mut host, task) = session().await;
    let mut large = writer(1, CHUNK + 1);
    assert!(
        !large
            .write_next(&mut host.writer, transport())
            .await
            .unwrap()
    );
    assert!(
        writer(3, 1)
            .write_next(&mut host.writer, transport())
            .await
            .unwrap()
    );
    for (id, bytes) in [(3, 1), (1, CHUNK + 1)] {
        if id == 1 {
            assert!(
                large
                    .write_next(&mut host.writer, transport())
                    .await
                    .unwrap()
            );
        }
        let reply = receive(&mut host).await;
        assert_eq!(
            reply.message,
            Message::Result {
                id,
                result: json!({"id": id})
            }
        );
        assert_eq!(reply.payload, call(id, bytes).payload);
    }
    shutdown(&mut host, task).await;
}

async fn invalid_fragments() {
    let mut first = Vec::new();
    let mut last = Vec::new();
    let mut large = writer(1, CHUNK + 1);
    assert!(!large.write_next(&mut first, transport()).await.unwrap());
    assert!(large.write_next(&mut last, transport()).await.unwrap());
    let mut cancelled = first.clone();
    write_frame(&mut cancelled, &Frame::control(Message::Cancel { id: 1 }))
        .await
        .unwrap();
    cancelled.extend_from_slice(&last);
    // 只修改声明长度，避免为超额首片分配完整正文
    let mut over_budget = first.clone();
    let full =
        large.frame().payload_bytes() - (CHUNK + 1) as u64 + FrameBudget::DEFAULT_BYTES as u64;
    over_budget[4..12].copy_from_slice(&full.to_be_bytes());
    assert!(
        !writer(3, CHUNK + 1)
            .write_next(&mut over_budget, transport())
            .await
            .unwrap()
    );
    let mut early_credit = first.clone();
    write_frame(
        &mut early_credit,
        &Frame::control(Message::Credit {
            id: 1,
            bytes: 1,
            frames: 1,
        }),
    )
    .await
    .unwrap();
    for wire in [last, cancelled, first.repeat(2), over_budget, early_credit] {
        let (mut host, task) = session().await;
        host.writer.write_all(&wire).await.unwrap();
        host.writer.shutdown().await.unwrap();
        assert!(matches!(
            task.await.unwrap(),
            Err(SessionError::Frame(FrameError::Length))
        ));
    }
}

#[tokio::test]
async fn negotiated_session_reassembles_by_id_and_rejects_invalid_fragments() {
    // 仅子进程接收协商提议，避免修改并行测试共享的环境
    const CHILD: &str = "CPR_TEST_CALL_CHUNKS";
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "client::frame::chunks::negotiated_session_reassembles_by_id_and_rejects_invalid_fragments",
            ])
            .env(CHILD, "1")
            .env(CallTransport::ENV, CHUNK.to_string())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        interleaved_calls().await;
        invalid_fragments().await;
    })
    .await
    .unwrap();
}
