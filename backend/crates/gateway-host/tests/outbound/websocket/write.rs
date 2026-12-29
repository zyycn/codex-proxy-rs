//! 受管 WebSocket 大消息透明分帧、慢写入与并发关闭

use std::{sync::Arc, time::Duration};

use bytes::Bytes;
use futures::{SinkExt as _, StreamExt as _};
use gateway_core::upstream::UpstreamSendState;
use gateway_host::outbound::WebSocketMessage;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

use super::{MIB, WAIT, elapse, pair};

#[tokio::test]
async fn default_peer_reassembles_masked_text_with_split_utf8_and_empty_messages() {
    let (connection, mut peer) = pair().await;
    let mut text = "a".repeat(MIB - 1);
    text.push('界');
    text.push_str(&"x".repeat(16 * MIB));
    for text in [text, String::new()] {
        let (sent, received) = tokio::join!(
            connection.send(WebSocketMessage::Text(text.clone()), WAIT),
            peer.next(),
        );
        sent.unwrap();
        assert!(
            matches!(received.unwrap().unwrap(), Message::Text(result) if result.as_str() == text)
        );
    }
}

#[tokio::test]
async fn slow_write_does_not_block_reads_or_trigger_a_heartbeat_timeout() {
    let (connection, mut peer) = pair().await;
    let data = Bytes::from(vec![0x33; 64 * MIB]);
    let upload = connection.send(
        WebSocketMessage::Binary(data.clone()),
        Duration::from_secs(120),
    );
    tokio::pin!(upload);
    assert!(futures::poll!(&mut upload).is_pending());
    elapse(25).await;
    peer.send(Message::Ping(Bytes::from_static(b"busy")))
        .await
        .unwrap();
    peer.send(Message::Text("ready".into())).await.unwrap();
    elapse(11).await;
    assert!(
        matches!(connection.read(WAIT).await.unwrap(), Some(WebSocketMessage::Text(text)) if text == "ready")
    );
    let (sent, ()) = tokio::join!(upload, async {
        let first = timeout(WAIT, peer.next()).await.unwrap().unwrap().unwrap();
        let second = timeout(WAIT, peer.next()).await.unwrap().unwrap().unwrap();
        let (pong, message) = if first.is_pong() {
            (first, second)
        } else {
            (second, first)
        };
        assert_eq!(pong, Message::Pong(Bytes::from_static(b"busy")));
        assert!(matches!(message, Message::Binary(result) if result == data));
    });
    sent.unwrap();
    assert!(!connection.is_closed());
}

#[tokio::test]
async fn peer_close_during_upload_distinguishes_queued_and_started_writes() {
    let (connection, mut peer) = pair().await;
    let connection = Arc::new(connection);
    let active = Arc::clone(&connection);
    let upload = tokio::spawn(async move {
        active
            .send(WebSocketMessage::Binary(vec![1; 32 * MIB].into()), WAIT)
            .await
    });
    let mut header = [0_u8; 2];
    let n = timeout(WAIT, peer.get_ref().peek(&mut header))
        .await
        .unwrap()
        .unwrap();
    assert!(n > 0);
    let waiting = connection.send(WebSocketMessage::Text("later".into()), WAIT);
    tokio::pin!(waiting);
    assert!(futures::poll!(&mut waiting).is_pending());
    peer.close(None).await.unwrap();
    timeout(WAIT, connection.closed()).await.unwrap();
    assert_eq!(
        upload.await.unwrap().unwrap_err().send_state,
        UpstreamSendState::Sent
    );
    assert_eq!(
        waiting.await.unwrap_err().send_state,
        UpstreamSendState::NotSent
    );
    connection.close().await;
}

#[tokio::test]
async fn cancelling_a_partial_upload_revokes_the_socket() {
    let (connection, mut peer) = pair().await;
    {
        let upload = connection.send(WebSocketMessage::Binary(vec![0; 32 * MIB].into()), WAIT);
        tokio::pin!(upload);
        assert!(futures::poll!(&mut upload).is_pending());
    }
    assert!(connection.is_closed());
    assert!(
        timeout(WAIT, peer.next())
            .await
            .unwrap()
            .is_none_or(|message| message.is_err())
    );
}
