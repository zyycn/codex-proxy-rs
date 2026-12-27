//! 流信用等待、迟到信用、事件上限与资源流期限测试

use super::*;

#[tokio::test(start_paused = true)]
async fn stream_waits_for_each_fragment_credit_and_numbers_across_events() {
    let (mut host, task) = start_session(TestHandler::default()).await;
    send_call(&mut host, 1, "stream", json!({}), Vec::new()).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(25), read_frame(&mut host.reader))
            .await
            .is_err()
    );
    let mut bytes = 3;
    for (sequence, (expected, more)) in [
        (&b"abc"[..], true),
        (b"d", false),
        (b"efg", true),
        (b"h", false),
    ]
    .into_iter()
    .enumerate()
    {
        if sequence != 0 {
            assert!(
                tokio::time::timeout(Duration::from_millis(25), read_frame(&mut host.reader))
                    .await
                    .is_err()
            );
        }
        send_control(
            &mut host,
            Message::Credit {
                id: 1,
                bytes,
                frames: 1,
            },
        )
        .await;
        if sequence == 0 {
            assert!(matches!(
                receive(&mut host).await.message,
                Message::Result { id: 1, .. }
            ));
        }
        assert_eq!(
            receive(&mut host).await,
            Frame {
                message: Message::Stream {
                    id: 1,
                    sequence: sequence as u64,
                    more
                },
                payload: expected.to_vec(),
            }
        );
        bytes = expected.len() as u32;
    }
    assert!(matches!(
        receive(&mut host).await.message,
        Message::End { id: 1, error: None }
    ));

    shutdown(&mut host, task).await;
}

#[tokio::test]
async fn buffered_stream_validates_event_size_and_count_before_result() {
    let (mut host, task) = start_session(TestHandler::default()).await;
    for (id, method, expected) in [
        (1, "oversized_stream", ErrorCode::Capacity),
        (3, "too_many_chunks", ErrorCode::Capacity),
        (5, "payload_stream", ErrorCode::InvalidInput),
    ] {
        send_call(&mut host, id, method, json!({}), Vec::new()).await;
        send_control(
            &mut host,
            Message::Credit {
                id,
                bytes: 4,
                frames: 1,
            },
        )
        .await;
        assert!(matches!(
            receive(&mut host).await.message,
            Message::Error { id: observed, error } if observed == id && error.code == expected
        ));
    }
    shutdown(&mut host, task).await;
}

#[tokio::test(start_paused = true)]
async fn cancellation_or_deadline_interrupts_an_event_waiting_for_more_credit() {
    let (mut host, task) = start_session(TestHandler::default()).await;
    for id in [1, 3] {
        send_call_with_timeout(
            &mut host,
            id,
            "stream",
            json!({}),
            Vec::new(),
            Duration::from_millis(200),
        )
        .await;
        send_control(
            &mut host,
            Message::Credit {
                id,
                bytes: 3,
                frames: 1,
            },
        )
        .await;
        assert!(matches!(
            receive(&mut host).await.message,
            Message::Result { id: observed, .. } if observed == id
        ));
        assert!(matches!(
            receive(&mut host).await.message,
            Message::Stream { id: observed, sequence: 0, more: true } if observed == id
        ));
        if id == 1 {
            send_control(&mut host, Message::Cancel { id }).await;
            assert!(matches!(
                receive(&mut host).await.message,
                Message::Cancelled { id: 1 }
            ));
        } else {
            assert!(matches!(
                receive(&mut host).await.message,
                Message::End {
                    id: 3,
                    error: Some(PluginFault {
                        code: ErrorCode::Timeout,
                        ..
                    })
                }
            ));
        }
    }
    send_call(&mut host, 5, "echo", json!(5), Vec::new()).await;
    assert!(matches!(
        receive(&mut host).await.message,
        Message::Result { id: 5, .. }
    ));
    shutdown(&mut host, task).await;
}

#[tokio::test]
async fn configured_chunk_limit_splits_an_event_even_with_spare_credit() {
    let (mut host, task) = start_session(TestHandler::default()).await;
    let size = MAXIMUM_STREAM_CHUNK_BYTES;
    let event = vec![0x42; size * 2 + 1];
    let bytes = event.len() as u32;
    send_call(&mut host, 1, "payload_stream", json!({}), event).await;
    send_control(
        &mut host,
        Message::Credit {
            id: 1,
            bytes,
            frames: 3,
        },
    )
    .await;
    assert!(matches!(
        receive(&mut host).await.message,
        Message::Result { id: 1, .. }
    ));
    for (sequence, length) in [size, size, 1].into_iter().enumerate() {
        assert_eq!(
            receive(&mut host).await,
            Frame {
                message: Message::Stream {
                    id: 1,
                    sequence: sequence as u64,
                    more: sequence < 2
                },
                payload: vec![0x42; length],
            }
        );
    }
    assert!(matches!(
        receive(&mut host).await.message,
        Message::End { id: 1, error: None }
    ));
    shutdown(&mut host, task).await;
}

#[tokio::test]
async fn late_credit_after_a_long_stream_terminal_does_not_close_the_session() {
    let (mut host, task) = start_session(TestHandler::default()).await;
    send_call(&mut host, 1, "long_stream", json!({}), Vec::new()).await;
    send_control(
        &mut host,
        Message::Credit {
            id: 1,
            bytes: 1,
            frames: 1,
        },
    )
    .await;
    assert!(matches!(
        receive(&mut host).await.message,
        Message::Result { id: 1, .. }
    ));
    for sequence in 0..16 {
        assert!(matches!(
            receive(&mut host).await,
            Frame {
                message: Message::Stream { id: 1, sequence: observed, more: false },
                payload,
            } if observed == sequence && payload == b"x"
        ));
        send_control(
            &mut host,
            Message::Credit {
                id: 1,
                bytes: 1,
                frames: 1,
            },
        )
        .await;
    }
    assert!(matches!(
        receive(&mut host).await.message,
        Message::End { id: 1, error: None }
    ));

    send_call(&mut host, 3, "echo", json!("still-ready"), Vec::new()).await;
    assert!(matches!(
        receive(&mut host).await.message,
        Message::Result { id: 3, result } if result == json!("still-ready")
    ));
    shutdown(&mut host, task).await;
}

#[tokio::test]
async fn malformed_late_credit_remains_a_protocol_error() {
    let (mut host, task) = start_session(TestHandler::default()).await;
    send_call(&mut host, 1, "echo", json!({}), Vec::new()).await;
    assert!(matches!(
        receive(&mut host).await.message,
        Message::Result { id: 1, .. }
    ));

    send_control(
        &mut host,
        Message::Credit {
            id: 1,
            bytes: 0,
            frames: 1,
        },
    )
    .await;
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("protocol error did not close the session")
            .expect("plugin session task panicked"),
        Err(SessionError::Protocol)
    ));
}

#[tokio::test]
async fn dynamic_stream_ends_with_one_error_when_an_event_exceeds_the_limit() {
    let (mut host, task) = start_session(TestHandler::default()).await;
    send_call(
        &mut host,
        1,
        "dynamic_oversized_stream",
        json!({}),
        Vec::new(),
    )
    .await;
    send_control(
        &mut host,
        Message::Credit {
            id: 1,
            bytes: 4,
            frames: 1,
        },
    )
    .await;

    assert!(matches!(
        receive(&mut host).await.message,
        Message::Result { id: 1, .. }
    ));
    assert!(matches!(
        receive(&mut host).await.message,
        Message::End {
            id: 1,
            error: Some(PluginFault {
                code: ErrorCode::Capacity,
                ..
            }),
        }
    ));

    shutdown(&mut host, task).await;
}

#[tokio::test(start_paused = true)]
async fn resource_stream_keeps_callbacks_and_credit_alive_after_the_initial_deadline() {
    let (mut host, task) = start_session(TestHandler::default()).await;
    let mut context = context(1, Duration::from_millis(500));
    context.resource_stream = true;
    write_frame(
        &mut host.writer,
        &Frame::control(Message::Call {
            id: 1,
            method: "resource_stream".into(),
            context,
            params: json!({}),
        }),
    )
    .await
    .unwrap();
    send_control(
        &mut host,
        Message::Credit {
            id: 1,
            bytes: 16,
            frames: 2,
        },
    )
    .await;
    assert!(matches!(
        receive(&mut host).await.message,
        Message::Result { id: 1, .. }
    ));
    let Message::Callback {
        id, parent_id: 1, ..
    } = receive(&mut host).await.message
    else {
        panic!("stream callback must survive initial timeout");
    };
    send_control(
        &mut host,
        Message::Result {
            id,
            result: json!({}),
        },
    )
    .await;
    assert!(
        matches!(receive(&mut host).await, Frame { message: Message::Stream { id: 1, sequence: 0, more: false }, payload } if payload == b"live")
    );
    assert!(matches!(
        receive(&mut host).await.message,
        Message::End { id: 1, error: None }
    ));
    shutdown(&mut host, task).await;
}
