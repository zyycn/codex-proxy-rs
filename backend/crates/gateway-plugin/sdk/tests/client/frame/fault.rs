//! 错误详情、二进制响应和异常分段的帧边界

use gateway_plugin_sdk::{
    ErrorCode, FaultResponse, Frame, FrameError, Message, PluginFault, SendState,
    call::middleware::MiddlewareHeader,
    client::{EncodedFrame, read_frame, write_frame},
};
use serde_json::json;

use super::decode::prefix;

fn response_fault() -> PluginFault {
    let mut fault = PluginFault::new(ErrorCode::Rejected, "private message".repeat(25_000));
    fault.http_status = Some(429);
    fault.send_state = SendState::Ambiguous;
    fault.details = Some(json!({"reason":"x".repeat(1024 * 1024)}));
    fault.response = Some(Box::new(FaultResponse {
        status: 429,
        content_type: Some(vec![0xff, 0]),
        headers: vec![
            MiddlewareHeader {
                name: "x-repeat".into(),
                value: vec![0xfe, 0x7f],
            },
            MiddlewareHeader {
                name: "x-repeat".into(),
                value: Vec::new(),
            },
        ],
        body: vec![0xff; 1024 * 1024],
    }));
    fault
}

#[tokio::test]
async fn both_error_terminals_preserve_business_fields_and_raw_response_bytes() {
    for message in [
        Message::Error {
            id: 1,
            error: response_fault(),
        },
        Message::End {
            id: 1,
            error: Some(response_fault()),
        },
    ] {
        let frame = Frame::control(message);
        assert!(!format!("{frame:?}").contains("private message"));
        let mut bytes = Vec::new();
        EncodedFrame::new(frame.clone())
            .unwrap()
            .write(&mut bytes)
            .await
            .unwrap();
        let mut direct = Vec::new();
        write_frame(&mut direct, &frame).await.unwrap();
        assert_eq!(direct, bytes);
        let header_bytes = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        assert!(header_bytes < 128);
        let header: serde_json::Value =
            serde_json::from_slice(&bytes[12..12 + header_bytes]).unwrap();
        let binary = 12 + header_bytes + header["data_bytes"].as_u64().unwrap() as usize;
        assert_eq!(&bytes[binary..binary + 4], &[0xff, 0, 0xfe, 0x7f]);
        assert_eq!(bytes.len() - binary - 4, 1024 * 1024);
        let next = Frame::control(Message::End { id: 3, error: None });
        write_frame(&mut bytes, &next).await.unwrap();
        let mut reader = bytes.as_slice();
        assert_eq!(read_frame(&mut reader).await.unwrap(), frame);
        assert_eq!(read_frame(&mut reader).await.unwrap(), next);
        assert!(reader.is_empty());
    }
}

#[tokio::test]
async fn invalid_response_layout_is_refused_before_reading_any_attachment() {
    for response in [
        json!(null),
        json!({"status":400,"headers":[],"body_bytes":1}),
        json!({"status":400,"content_type_bytes":usize::MAX,"headers":[],"body_bytes":3}),
        json!({"status":400,"headers":[{"name":"x","value_bytes":1}],"body_bytes":2}),
    ] {
        let data = serde_json::to_vec(&json!({
            "code":"rejected","message":"x","send_state":"sent","response":response
        }))
        .unwrap();
        let mut bytes = prefix(
            json!({"type":"error","id":1,"data_bytes":data.len()}),
            data.len() + 2,
        );
        bytes.extend_from_slice(&data);
        bytes.extend_from_slice(&[1, 2]);
        let mut reader = bytes.as_slice();
        assert!(matches!(
            read_frame(&mut reader).await,
            Err(FrameError::Length)
        ));
        assert_eq!(reader, [1, 2]);
    }
    let frame = Frame {
        message: Message::Error {
            id: 1,
            error: response_fault(),
        },
        payload: vec![1],
    };
    assert!(matches!(EncodedFrame::new(frame), Err(FrameError::Length)));
}

#[tokio::test]
async fn unparseable_details_never_change_rejection_or_send_state() {
    let mut fault = response_fault();
    let mut value = json!(1);
    for _ in 0..126 {
        value = serde_json::Value::Array(vec![value]);
    }
    // 错误对象本身占用一层，合法深度与显式 null 都应原样保留
    for (details, too_deep) in [
        (json!(null), false),
        (value.clone(), false),
        (serde_json::Value::Array(vec![value]), true),
    ] {
        fault.details = Some(details);
        let frame = Frame::control(Message::Error {
            id: 1,
            error: fault.clone(),
        });
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &frame).await.unwrap();
        if too_deep {
            fault.details = None;
        }
        assert_eq!(
            read_frame(&mut bytes.as_slice()).await.unwrap().message,
            Message::Error {
                id: 1,
                error: fault.clone()
            }
        );
    }
}
