//! 验证共享正文切片、字节额度和大帧独占时的排队及释放

use std::time::Duration;

use bytes::Bytes;
use gateway_plugin_sdk::{
    Message,
    client::{EncodedFrame, FrameBudget, read_frame},
};
use serde_json::json;

#[tokio::test(start_paused = true)]
async fn data_queue_limits_bytes_without_capping_single_frames() {
    let encoded = |payload| {
        EncodedFrame::from_parts(
            Message::Result {
                id: 1,
                result: json!({}),
            },
            payload,
        )
        .unwrap()
    };
    let payload = Bytes::from_static(b"abcdef");
    let small = encoded(payload.slice(1..3));
    let large = encoded(payload);
    // 短帧连同 JSON 占 4 字节，大帧占 8 字节
    let budget = FrameBudget::new(7).unwrap();
    let wait = Duration::from_millis(10);
    let first = budget.reserve(&small).await.unwrap();
    assert_eq!(budget.reserved_bytes(), 4);
    assert!(
        tokio::time::timeout(wait, budget.reserve(&small))
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(wait, budget.reserve(&large))
            .await
            .is_err()
    );
    drop(first);
    let exclusive = tokio::time::timeout(wait, budget.reserve(&large))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(budget.reserved_bytes(), 7);
    assert!(
        tokio::time::timeout(wait, budget.reserve(&small))
            .await
            .is_err()
    );
    let mut bytes = Vec::new();
    large.write(&mut bytes).await.unwrap();
    drop(exclusive);
    let _second = budget.reserve(&small).await.unwrap();
    small.write(&mut bytes).await.unwrap();
    let mut wire = bytes.as_slice();
    assert_eq!(read_frame(&mut wire).await.unwrap().payload, b"abcdef");
    assert_eq!(read_frame(&mut wire).await.unwrap().payload, b"bc");
    assert!(wire.is_empty());
}
