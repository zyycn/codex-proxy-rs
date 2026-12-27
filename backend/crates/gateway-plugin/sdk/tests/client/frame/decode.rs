//! 帧头类型和分段长度必须在分配载荷前通过检查

use gateway_plugin_sdk::{
    Frame, FrameError, FrameHeader, MAX_STREAM_EVENT_BYTES, Message,
    client::{read_frame, write_frame},
};
use serde_json::json;

use super::METADATA_LIMIT;

pub(super) fn prefix(header: serde_json::Value, total: usize) -> Vec<u8> {
    let header = serde_json::to_vec(&header).unwrap();
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&(header.len() as u32).to_be_bytes());
    bytes.extend_from_slice(&(total as u64).to_be_bytes());
    bytes.extend_from_slice(&header);
    bytes
}

#[tokio::test]
async fn invalid_metadata_lengths_fail_before_reading_the_frame_body() {
    let mut header = [0; 12];
    assert!(matches!(
        read_frame(&mut header.as_slice()).await,
        Err(FrameError::Length)
    ));
    header[..4].copy_from_slice(&(METADATA_LIMIT as u32 + 1).to_be_bytes());
    assert!(matches!(
        read_frame(&mut header.as_slice()).await,
        Err(FrameError::TooLarge {
            maximum: METADATA_LIMIT,
            ..
        })
    ));
}

#[tokio::test]
async fn invalid_prefix_lengths_cannot_consume_the_following_frame() {
    for (header, total) in [
        (json!({"type":"cancel","id":1}), 1),
        (json!({"type":"stream","id":1,"sequence":0,"more":false}), 0),
        (json!({"type":"hello","data_bytes":10}), 11),
        (json!({"type":"result","id":1,"data_bytes":101}), 100),
        (json!({"type":"result","id":1,"data_bytes":0}), 0),
        (
            json!({"type":"call","id":1,"method":"echo","context_bytes":11,"data_bytes":10}),
            20,
        ),
        (
            json!({"type":"call","id":1,"method":"echo","context_bytes":0,"data_bytes":10}),
            10,
        ),
        (
            json!({"type":"call","id":1,"method":"echo","context_bytes":usize::MAX,"data_bytes":1}),
            usize::MAX,
        ),
        (json!({"type":"error","id":1,"data_bytes":0}), 0),
        (json!({"type":"end","id":1,"data_bytes":0}), 1),
    ] {
        let mut bytes = prefix(header, total);
        let next = Frame::control(Message::Cancel { id: 3 });
        write_frame(&mut bytes, &next).await.unwrap();
        let mut reader = bytes.as_slice();
        assert!(matches!(
            read_frame(&mut reader).await,
            Err(FrameError::Length)
        ));
        assert_eq!(read_frame(&mut reader).await.unwrap(), next);
    }
}

#[tokio::test]
async fn metadata_only_accepts_fields_owned_by_the_frame_type() {
    for (mut header, field) in [
        (json!({"type":"shutdown"}), "data_bytes"),
        (json!({"type":"quiesce"}), "id"),
        (json!({"type":"cancel","id":1}), "data_bytes"),
        (
            json!({"type":"result","id":1,"data_bytes":100}),
            "context_bytes",
        ),
        (json!({"type":"error","id":1,"data_bytes":1}), "extra"),
        (json!({"type":"hello","data_bytes":1}), "extra"),
    ] {
        serde_json::from_value::<FrameHeader>(header.clone()).unwrap();
        header[field] = json!(1);
        let bytes = prefix(header, 0);
        assert!(matches!(
            read_frame(&mut bytes.as_slice()).await,
            Err(FrameError::Metadata(_))
        ));
    }
}

#[tokio::test]
async fn metadata_requires_stream_fragment_flag_and_error_data_length() {
    for header in [
        json!({"type":"stream","id":1,"sequence":0}),
        json!({"type":"error","id":1}),
    ] {
        let bytes = prefix(header, 0);
        assert!(matches!(
            read_frame(&mut bytes.as_slice()).await,
            Err(FrameError::Metadata(_))
        ));
    }
}

#[tokio::test]
async fn oversized_stream_length_is_rejected_before_io() {
    let too_large = MAX_STREAM_EVENT_BYTES + 1;
    let bytes = prefix(
        json!({"type":"stream","id":1,"sequence":0,"more":false}),
        too_large,
    );
    assert!(matches!(read_frame(&mut bytes.as_slice()).await,
        Err(FrameError::TooLarge { actual, maximum: MAX_STREAM_EVENT_BYTES, .. }) if actual == too_large));
    let frame = Frame {
        message: Message::Stream {
            id: 1,
            sequence: 0,
            more: false,
        },
        payload: vec![0; too_large],
    };
    let mut writer = Vec::new();
    assert!(matches!(
        write_frame(&mut writer, &frame).await,
        Err(FrameError::TooLarge { .. })
    ));
    assert!(writer.is_empty());
}
