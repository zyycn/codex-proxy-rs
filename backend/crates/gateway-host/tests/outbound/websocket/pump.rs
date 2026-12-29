//! 受管 WebSocket 跨空闲期保活、断开通知、接收顺序与容量边界

use bytes::Bytes;
use futures::{SinkExt as _, StreamExt as _};
use gateway_core::upstream::UpstreamSendState;
use gateway_host::outbound::{HttpErrorKind, WebSocketMessage};
use tokio::{io::AsyncWriteExt as _, net::TcpStream, time::timeout};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        protocol::frame::{
            Frame,
            coding::{Data, OpCode},
        },
    },
};

use super::{MIB, WAIT, elapse, pair};

#[tokio::test]
async fn heartbeat_keeps_the_original_socket_live_across_idle_turns() {
    let (connection, mut peer) = pair().await;
    peer.send(Message::Ping(Bytes::from_static(b"idle")))
        .await
        .unwrap();
    assert_eq!(
        timeout(WAIT, peer.next()).await.unwrap().unwrap().unwrap(),
        Message::Pong(Bytes::from_static(b"idle"))
    );
    for _ in 0..3 {
        elapse(25).await;
        assert!(matches!(
            timeout(WAIT, peer.next()).await.unwrap().unwrap().unwrap(),
            Message::Ping(_)
        ));
        // 确保 Pong 已被接收，之后才能快进至下次心跳
        peer.send(Message::Ping(Bytes::from_static(b"ack")))
            .await
            .unwrap();
        assert_eq!(
            timeout(WAIT, peer.next()).await.unwrap().unwrap().unwrap(),
            Message::Pong(Bytes::from_static(b"ack"))
        );
    }
    connection
        .send(WebSocketMessage::Text("delta".into()), WAIT)
        .await
        .unwrap();
    assert_eq!(
        peer.next().await.unwrap().unwrap(),
        Message::Text("delta".into())
    );
}

#[tokio::test]
async fn mismatched_pong_expires_and_rejects_new_writes_before_sending() {
    let (connection, mut peer) = pair().await;
    let closed = connection.closed();
    elapse(25).await;
    assert!(matches!(
        timeout(WAIT, peer.next()).await.unwrap().unwrap().unwrap(),
        Message::Ping(_)
    ));
    // 直接写线上的 Pong，避免库自动刷出与 Ping 匹配的回复
    peer.get_mut().write_all(&[0x8a, 1, 42]).await.unwrap();
    elapse(11).await;
    timeout(WAIT, closed).await.unwrap();
    assert!(connection.is_closed());
    assert_eq!(
        connection.read(WAIT).await.err().unwrap().kind(),
        HttpErrorKind::Timeout
    );
    let failure = connection
        .send(WebSocketMessage::Text("late".into()), WAIT)
        .await
        .unwrap_err();
    assert_eq!(failure.send_state, UpstreamSendState::NotSent);
}

#[tokio::test]
async fn idle_close_and_eof_preserve_queued_data_before_termination() {
    for clean in [true, false] {
        let (connection, mut peer) = pair().await;
        let closed = connection.closed();
        peer.send(Message::Text("text".into())).await.unwrap();
        peer.send(Message::Binary(Bytes::from_static(b"payload")))
            .await
            .unwrap();
        if clean {
            peer.close(None).await.unwrap();
        }
        drop(peer);
        timeout(WAIT, closed).await.unwrap();
        timeout(WAIT, connection.closed()).await.unwrap();
        assert!(
            matches!(connection.read(WAIT).await.unwrap(), Some(WebSocketMessage::Text(value)) if value == "text")
        );
        assert!(
            matches!(connection.read(WAIT).await.unwrap(), Some(WebSocketMessage::Binary(value)) if value == b"payload"[..])
        );
        let end = connection.read(WAIT).await;
        if clean {
            assert!(end.unwrap().is_none());
        } else {
            assert_eq!(end.err().unwrap().kind(), HttpErrorKind::Response);
        }
        assert!(connection.read(WAIT).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn frame_limit_is_checked_on_the_declared_length() {
    let (connection, mut peer) = pair().await;
    let size = 16 * MIB + 1;
    let mut header = vec![0x82, 127];
    header.extend((size as u64).to_be_bytes());
    peer.get_mut().write_all(&header).await.unwrap();
    let error = connection.read(WAIT).await.err().unwrap();
    assert_eq!(error.kind(), HttpErrorKind::Capacity);
    assert_eq!(error.reason(), "websocket_frame_too_large");
    assert_eq!(error.size_limit(), Some((size, 16 * MIB)));
    assert_eq!(error.send_state, UpstreamSendState::Sent);
    assert!(connection.is_closed());
}

async fn send_fragmented(peer: &mut WebSocketStream<TcpStream>, extra: bool) {
    let chunk = Bytes::from(vec![0x31; 16 * MIB]);
    for part in 0..4 {
        let opcode = if part == 0 {
            Data::Binary
        } else {
            Data::Continue
        };
        let frame = Frame::message(chunk.clone(), OpCode::Data(opcode), part == 3 && !extra);
        peer.send(Message::Frame(frame)).await.unwrap();
    }
    if extra {
        peer.send(Message::Frame(Frame::message(
            Bytes::from_static(b"x"),
            OpCode::Data(Data::Continue),
            true,
        )))
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn fragmented_limit_applies_to_one_message_and_to_queued_bytes() {
    let (connection, mut peer) = pair().await;
    send_fragmented(&mut peer, false).await;
    peer.send(Message::Text("overflow".into())).await.unwrap();
    timeout(WAIT, connection.closed()).await.unwrap();
    assert!(
        matches!(connection.read(WAIT).await.unwrap(), Some(WebSocketMessage::Binary(value)) if value.len() == 64 * MIB)
    );
    let error = connection.read(WAIT).await.err().unwrap();
    assert_eq!(error.reason(), "websocket_queue_full");
    assert_eq!(error.kind(), HttpErrorKind::Capacity);

    let (connection, mut peer) = pair().await;
    send_fragmented(&mut peer, true).await;
    let error = connection.read(WAIT).await.err().unwrap();
    assert_eq!(error.kind(), HttpErrorKind::Capacity);
    assert_eq!(error.reason(), "websocket_message_too_large");
    assert_eq!(error.size_limit(), Some((64 * MIB + 1, 64 * MIB)));
}

#[tokio::test]
async fn a_brief_reader_pause_preserves_order_across_a_full_queue() {
    let (connection, mut peer) = pair().await;
    for sequence in 0_u32..=1024 {
        peer.feed(Message::Binary(sequence.to_be_bytes().to_vec().into()))
            .await
            .unwrap();
    }
    peer.flush().await.unwrap();
    // 模拟插件处理上一批消息，暂未发起下一次 read
    assert!(
        timeout(std::time::Duration::from_millis(100), connection.closed())
            .await
            .is_err()
    );
    for sequence in 0_u32..=1024 {
        assert!(matches!(
            connection.read(WAIT).await.unwrap(),
            Some(WebSocketMessage::Binary(value)) if value.as_ref() == sequence.to_be_bytes()
        ));
    }
    peer.send(Message::Ping(Bytes::from_static(b"ready")))
        .await
        .unwrap();
    assert_eq!(
        timeout(WAIT, peer.next()).await.unwrap().unwrap().unwrap(),
        Message::Pong(Bytes::from_static(b"ready"))
    );
}

#[tokio::test]
async fn empty_messages_also_consume_queue_slots() {
    let (connection, mut peer) = pair().await;
    for _ in 0..=1024 {
        peer.feed(Message::Binary(Bytes::new())).await.unwrap();
    }
    peer.flush().await.unwrap();
    timeout(WAIT, connection.closed()).await.unwrap();
    for _ in 0..1024 {
        assert!(
            matches!(connection.read(WAIT).await.unwrap(), Some(WebSocketMessage::Binary(value)) if value.is_empty())
        );
    }
    let error = connection.read(WAIT).await.err().unwrap();
    assert_eq!(error.reason(), "websocket_queue_full");
    assert_eq!(error.kind(), HttpErrorKind::Capacity);
}
