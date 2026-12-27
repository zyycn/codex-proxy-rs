//! 验证 SSE 编解码的多行数据、分块、BOM 与控制字段处理

use gateway_protocol::openai::sse::{
    DONE_SSE_FRAME, MAX_SSE_EVENT_BUFFER_BYTES, SseError, SseEvent, SseEventDecoder,
    encode_sse_event, encode_sse_event_with_metadata, parse_sse_events,
    response_failed_sse_data_from_error_event, response_failed_sse_event,
    response_failed_sse_event_with_id, single_line_sse_data, sse_frame_end, sse_frame_is_done,
};
use serde_json::json;

fn sse_body_has_done(body: &str) -> bool {
    body.trim_end_matches(['\r', '\n'])
        .ends_with(DONE_SSE_FRAME.trim_end_matches(['\r', '\n']))
}

#[test]
fn borrowed_sse_data_matches_full_parsing_and_rejects_ambiguous_frames() {
    for frame in [
        "event: delta\ndata: {\"type\":\"delta\"}\n\n",
        "event:delta\r\ndata:  文字\r\n\r\n",
        "data:{}",
        "data:",
        "event:\ndata: \\n\n\n",
    ] {
        let (name, data) = single_line_sse_data(frame).unwrap();
        let events = parse_sse_events(frame).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(name, events[0].event.as_deref());
        assert_eq!(data, events[0].data);
    }
    for frame in [
        "data: [DONE]\n\n",
        "data: [DONE]\nextra\n\n",
        "data: a\ndata: b\n\n",
        "data: a\n\ndata: b\n\n",
        "event: a\nevent: b\ndata: c\n\n",
        "id: a\ndata: x\n\n",
        "data: x\nretry: invalid\n\n",
        "\u{feff}data: a\n\n",
        ": heartbeat\n\n",
    ] {
        assert!(single_line_sse_data(frame).is_none(), "{frame:?}");
    }
    let oversized = format!("data: {}", "x".repeat(MAX_SSE_EVENT_BUFFER_BYTES));
    assert!(single_line_sse_data(&oversized).is_none());
}

#[test]
fn parser_should_preserve_multiline_data_id_and_retry() {
    let input = concat!(
        ": keep-alive\n",
        "event: response.output_text.delta\n",
        "id: evt_1\n",
        "retry: 250\n",
        "data: {\"delta\":\"hello\"}\n",
        "data: second-line\n\n",
    );

    assert_eq!(
        parse_sse_events(input).expect("valid SSE"),
        vec![SseEvent {
            event: Some("response.output_text.delta".to_owned()),
            data: "{\"delta\":\"hello\"}\nsecond-line".to_owned(),
            id: Some("evt_1".to_owned()),
            retry: Some(250),
        }]
    );
}

#[test]
fn parser_should_ignore_a_leading_utf8_bom() {
    let input = concat!(
        "\u{feff}event: response.created\n",
        "data: {\"type\":\"response.created\"}\n\n",
    );

    assert_eq!(
        parse_sse_events(input).expect("SSE with BOM"),
        vec![SseEvent {
            event: Some("response.created".to_owned()),
            data: "{\"type\":\"response.created\"}".to_owned(),
            id: None,
            retry: None,
        }]
    );
}

#[test]
fn incremental_decoder_should_ignore_bom_only_at_the_stream_start() {
    let mut decoder = SseEventDecoder::default();
    let first = decoder
        .push(
            concat!(
                "\u{feff}event: response.created\n",
                "data: {\"type\":\"response.created\"}\n\n",
            )
            .as_bytes(),
        )
        .expect("first SSE frame");
    let second = decoder
        .push(
            concat!(
                "\u{feff}event: response.completed\n",
                "data: {\"type\":\"response.completed\"}\n\n",
            )
            .as_bytes(),
        )
        .expect("second SSE frame");

    assert_eq!(first[0].event.as_deref(), Some("response.created"));
    assert_eq!(second[0].event, None);
}

#[test]
fn parser_should_ignore_done_control_frame() {
    assert!(
        parse_sse_events(DONE_SSE_FRAME)
            .expect("valid done frame")
            .is_empty()
    );
}

#[test]
fn parser_should_reject_invalid_retry_value() {
    assert_eq!(
        parse_sse_events("retry: later\ndata: hello\n\n"),
        Err(SseError::InvalidRetry("later".to_owned()))
    );
}

#[test]
fn parser_should_convert_non_sse_json_error_to_a_safe_error_event() {
    let events = parse_sse_events(r#"{"detail":"upstream unavailable","secret":"drop"}"#)
        .expect("non-SSE response is representable");
    let data: serde_json::Value =
        serde_json::from_str(&events[0].data).expect("generated event JSON");

    assert_eq!(
        (
            events[0].event.as_deref(),
            data.pointer("/error/code")
                .and_then(serde_json::Value::as_str),
            data.pointer("/error/message")
                .and_then(serde_json::Value::as_str),
            events[0].data.contains("secret"),
        ),
        (
            Some("error"),
            Some("non_sse_response"),
            Some("upstream unavailable"),
            false,
        )
    );
}

#[test]
fn incremental_decoder_should_decode_across_arbitrary_chunk_boundaries() {
    let mut decoder = SseEventDecoder::default();
    decoder
        .push(b"event: response.created\ndata: {\"type\":\"response.")
        .expect("first chunk");

    let events = decoder
        .push(
            b"created\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\"}\n\n",
        )
        .expect("second chunk");

    assert_eq!(
        events
            .iter()
            .map(|event| event.event.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("response.created"), Some("response.completed")]
    );
}

#[test]
fn incremental_decoder_should_find_separators_split_at_every_byte_boundary() {
    // CRLF 分隔符按单字节到达时必须仍被识别；帧内容跨任意多次 push 不丢失
    let body = b"event: one\r\ndata: first\r\n\r\nevent: two\ndata: second\n\ndata: third\r\n\r\n";
    let mut decoder = SseEventDecoder::default();
    let mut events = Vec::new();
    for byte in body {
        events.extend(decoder.push(&[*byte]).expect("single-byte chunk"));
    }

    assert_eq!(
        events
            .iter()
            .map(|event| (event.event.as_deref(), event.data.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (Some("one"), "first"),
            (Some("two"), "second"),
            (None, "third"),
        ]
    );
}

#[test]
fn raw_frame_decoder_should_preserve_exact_frame_across_chunk_boundaries() {
    let raw = b": keep-alive\r\nid: evt_1\r\nevent: response.future\r\nretry: 250\r\ndata: { \"type\": \"response.future\", \"opaque\": true }\r\n\r\n";
    let mut decoder = SseEventDecoder::default();

    assert!(decoder.push_frames(&raw[..37]).is_empty());
    let frames = decoder.push_frames(&raw[37..]);

    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].raw(), raw);
    assert_eq!(
        frames[0].events()[0].event.as_deref(),
        Some("response.future")
    );
    assert_eq!(
        frames[0].events()[0].data,
        r#"{ "type": "response.future", "opaque": true }"#
    );
}

#[test]
fn raw_frame_decoder_keeps_frame_boundaries_with_a_large_frame_and_a_partial_tail() {
    let payload = format!(
        r#"{{"type":"response.future","opaque":"{}"}}"#,
        "x".repeat(8192)
    );
    for newline in ["\n", "\r\n"] {
        let frame = format!("event: response.future{newline}data: {payload}{newline}{newline}");
        let mut decoder = SseEventDecoder::default();
        let split = frame.len() - 1;
        assert!(decoder.push_frames(&frame.as_bytes()[..split]).is_empty());
        let frames = decoder.push_frames(b"\ndata: one\n\ndata: two\r\n\r\ndata: thr");
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].raw(), frame.as_bytes());
        assert_eq!(frames[0].events()[0].data, payload);
        assert_eq!(frames[1].raw(), b"data: one\n\n");
        assert_eq!(frames[2].raw(), b"data: two\r\n\r\n");
        let last = decoder.push_frames(b"ee\n\n");
        assert_eq!(last.len(), 1);
        assert_eq!(last[0].raw(), b"data: three\n\n");
        assert!(decoder.finish_frames().is_empty());
    }
}

#[test]
fn raw_frame_decoder_should_preserve_unparseable_frames_for_transparent_transport() {
    let invalid_retry = b"retry: later\ndata: opaque\n\n";
    let non_utf8 = b"data: \xff\n\n";
    let mut decoder = SseEventDecoder::default();

    let frames = decoder.push_frames(invalid_retry);
    assert_eq!(frames[0].raw(), invalid_retry);
    assert!(frames[0].events().is_empty());

    let frames = decoder.push_frames(non_utf8);
    assert_eq!(frames[0].raw(), non_utf8);
    assert!(frames[0].events().is_empty());
}

#[test]
fn raw_frame_decoder_finish_should_preserve_unparseable_trailing_frame() {
    let raw = b"retry: later\ndata: opaque";
    let mut decoder = SseEventDecoder::default();

    assert!(decoder.push_frames(raw).is_empty());
    let frames = decoder.finish_frames();

    assert_eq!(frames[0].raw(), raw);
    assert!(frames[0].events().is_empty());
}

#[test]
fn incremental_decoder_finish_should_decode_unterminated_final_frame() {
    let mut decoder = SseEventDecoder::default();
    assert!(
        decoder
            .push(b"event: response.completed\ndata: {\"type\":\"response.completed\"}")
            .expect("partial final frame")
            .is_empty()
    );
    let events = decoder.finish().expect("finish frame");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event.as_deref(), Some("response.completed"));
}

#[test]
fn incremental_decoder_should_reject_invalid_utf8_frame() {
    let mut decoder = SseEventDecoder::default();

    assert!(matches!(
        decoder.push(&[0xff, b'\n', b'\n']),
        Err(SseError::ParseError(_))
    ));
}

#[test]
fn incremental_decoder_should_accept_exact_limit_and_reject_one_byte_over() {
    let mut decoder = SseEventDecoder::default();
    let exact_limit = vec![b'x'; MAX_SSE_EVENT_BUFFER_BYTES];

    assert!(
        decoder
            .push(&exact_limit)
            .expect("exact pending limit remains valid")
            .is_empty()
    );
    assert_eq!(
        decoder.push(b"x"),
        Err(SseError::BufferExceeded {
            max_bytes: MAX_SSE_EVENT_BUFFER_BYTES,
        })
    );
}

#[test]
fn raw_frame_decoder_should_stream_oversized_unfinished_frame_and_resume_observation() {
    let oversized = vec![b'x'; MAX_SSE_EVENT_BUFFER_BYTES + 1];
    let mut decoder = SseEventDecoder::default();
    let mut raw = Vec::with_capacity(oversized.len() + 2);
    for frame in decoder.push_frames(&oversized) {
        raw.extend_from_slice(frame.raw());
    }

    assert!(!raw.is_empty());
    let tail = decoder.push_frames(b"\n\n");
    assert!(tail.iter().all(|frame| frame.events().is_empty()));
    for frame in tail {
        raw.extend_from_slice(frame.raw());
    }
    assert_eq!(raw.len(), oversized.len() + 2);
    assert_eq!(&raw[..oversized.len()], oversized.as_slice());
    assert_eq!(&raw[oversized.len()..], b"\n\n");

    let observed = decoder.push_frames(b"event: response.future\ndata: {\"ok\":true}\n\n");
    assert_eq!(observed.len(), 1);
    assert_eq!(
        observed[0].events()[0].event.as_deref(),
        Some("response.future")
    );
}

#[test]
fn encoder_should_round_trip_multiline_data() {
    let frame = encode_sse_event("response.output_text.delta", "first\nsecond");

    assert_eq!(
        parse_sse_events(&frame).expect("encoded SSE"),
        vec![SseEvent {
            event: Some("response.output_text.delta".to_owned()),
            data: "first\nsecond".to_owned(),
            id: None,
            retry: None,
        }]
    );
}

#[test]
fn encoder_should_round_trip_sse_id_and_retry() {
    let frame = encode_sse_event_with_metadata(
        "response.output_text.delta",
        "first\nsecond",
        Some("evt_42"),
        Some(750),
    );

    assert_eq!(
        parse_sse_events(&frame).expect("encoded SSE"),
        vec![SseEvent {
            event: Some("response.output_text.delta".to_owned()),
            data: "first\nsecond".to_owned(),
            id: Some("evt_42".to_owned()),
            retry: Some(750),
        }]
    );
}

#[test]
fn encoder_should_omit_metadata_that_sse_cannot_represent_as_one_field() {
    let frame = encode_sse_event_with_metadata(
        "future\nevent",
        r#"{"type":"future\nevent"}"#,
        Some("id\0with\nline"),
        None,
    );

    assert!(!frame.contains("event:"));
    assert!(!frame.contains("id:"));
    assert!(frame.contains(r#"data: {"type":"future\nevent"}"#));
}

#[test]
fn response_failed_event_should_match_openai_failure_shape() {
    let frame = response_failed_sse_event("server_error", "stream_disconnected", "closed early");
    let events = parse_sse_events(&frame).expect("generated frame");
    let data: serde_json::Value =
        serde_json::from_str(&events[0].data).expect("generated event JSON");

    assert_eq!(
        (
            events[0].event.as_deref(),
            data["type"].as_str(),
            data["response"]["status"].as_str(),
            data["response"]["error"]["type"].as_str(),
            data["response"]["error"]["code"].as_str(),
            data["response"]["error"]["message"].as_str(),
            data["error"] == data["response"]["error"],
            data["response"]["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("resp_proxy_")),
        ),
        (
            Some("response.failed"),
            Some("response.failed"),
            Some("failed"),
            Some("server_error"),
            Some("stream_disconnected"),
            Some("closed early"),
            true,
            true,
        )
    );
}

#[test]
fn response_failed_event_should_preserve_existing_response_id() {
    let frame = response_failed_sse_event_with_id(
        Some("resp_existing"),
        "server_error",
        "upstream_unavailable",
        "unavailable",
    );
    let event = parse_sse_events(&frame)
        .expect("generated frame")
        .into_iter()
        .next()
        .expect("one event");
    let data: serde_json::Value = serde_json::from_str(&event.data).expect("generated event JSON");

    assert_eq!(data["response"]["id"], "resp_existing");
}

#[test]
fn response_failed_projection_should_preserve_response_error_and_event_metadata() {
    let response = json!({
        "id": "resp_existing",
        "model": "gpt-test",
        "status": "in_progress",
        "future_response_field": {"keep": true}
    });
    let error_event = json!({
        "type": "error",
        "error": {
            "type": "service_unavailable_error",
            "code": "server_is_overloaded",
            "message": "overloaded",
            "param": null,
            "future_error_field": {"keep": true}
        },
        "sequence_number": 2,
        "future_event_field": {"keep": true}
    });

    let projected = response_failed_sse_data_from_error_event(
        Some(&response),
        Some("ignored_fallback"),
        &error_event,
    )
    .expect("wrapped error event should project");

    assert_eq!(
        projected,
        json!({
            "type": "response.failed",
            "response": {
                "id": "resp_existing",
                "model": "gpt-test",
                "status": "failed",
                "error": {
                    "type": "service_unavailable_error",
                    "code": "server_is_overloaded",
                    "message": "overloaded",
                    "param": null,
                    "future_error_field": {"keep": true}
                },
                "future_response_field": {"keep": true}
            },
            "sequence_number": 2,
            "future_event_field": {"keep": true}
        })
    );
}

#[test]
fn response_failed_projection_should_preserve_retry_advice_for_sse_clients() {
    let cases = [
        (
            json!({"Retry-After": "24"}),
            None,
            Some(json!({"retry-after": "24"})),
        ),
        (
            json!({"ReTrY-AfTeR": 15}),
            None,
            Some(json!({"retry-after": 15})),
        ),
        (
            json!({"Retry-After": "Wed, 21 Oct 2015 07:28:00 GMT"}),
            None,
            Some(json!({"retry-after": "Wed, 21 Oct 2015 07:28:00 GMT"})),
        ),
        (
            json!({"Retry-After": "24"}),
            Some(json!({"ReTrY-AfTeR": "7", "x-error-id": "keep"})),
            Some(json!({"ReTrY-AfTeR": "7", "x-error-id": "keep"})),
        ),
        (
            json!({"Retry-After": "24"}),
            Some(json!({"Retry-After": "0"})),
            Some(json!({"Retry-After": "0"})),
        ),
        (
            json!({"Retry-After": "24", "x-event-id": "event-only"}),
            Some(json!({"Retry-After": "later", "x-error-id": "keep"})),
            Some(json!({"retry-after": "24", "x-error-id": "keep"})),
        ),
        (
            json!({"Retry-After": "24"}),
            Some(json!(null)),
            Some(json!({"retry-after": "24"})),
        ),
        (json!({"Retry-After": ["24"]}), None, None),
        (json!({"Retry-After": "later"}), None, None),
        (json!({}), None, None),
    ];
    for (event_headers, error_headers, expected_headers) in cases {
        let mut error_event = json!({
            "type": "error",
            "status": 429,
            "headers": event_headers,
            "error": {
                "type": "rate_limit_error",
                "code": "turn_rate_limit_exceeded",
                "message": "Codex is at capacity, please try again later"
            }
        });
        if let Some(headers) = error_headers {
            error_event["error"]["headers"] = headers;
        }
        let projected =
            response_failed_sse_data_from_error_event(None, Some("resp_retry"), &error_event)
                .expect("wrapped error event should project");

        // 官方 SSE 解析器仅接收 response，无法回读事件顶层的等待提示
        assert_eq!(
            projected.pointer("/response/error/headers"),
            expected_headers.as_ref(),
            "upstream event: {error_event}"
        );
        assert_eq!(projected["headers"], error_event["headers"]);
    }
}

#[test]
fn done_frame_detection_should_require_exact_single_data_field() {
    assert_eq!(
        [
            "data: [DONE]\n\n",
            "data: [DONE]\r\n\r\n",
            "event: done\ndata: [DONE]\n\n",
            "data: [DONE]\ndata: extra\n\n",
            "data: [DONE] later\n\n",
        ]
        .map(sse_frame_is_done),
        [true, true, true, false, false]
    );
}

#[test]
fn body_done_detection_should_only_accept_a_terminal_done_frame() {
    assert_eq!(
        [
            "event: response.completed\ndata: {}\n\ndata: [DONE]\n\n",
            "data: [DONE]\r\n\r\n",
            "data: [DONE]\n\nevent: ping\ndata: {}\n\n",
        ]
        .map(sse_body_has_done),
        [true, true, false]
    );
}

#[test]
fn frame_end_should_support_lf_and_crlf_boundaries() {
    assert_eq!(
        [
            sse_frame_end(b"data: one\n\nremaining"),
            sse_frame_end(b"data: two\r\n\r\nremaining"),
            sse_frame_end(b"data: incomplete"),
            sse_frame_end(b"data: one\n\ndata: two\r\n\r\n"),
            sse_frame_end(b"data: one\r\n\r\ndata: two\n\n"),
            sse_frame_end(b"\r\n\r\n\n"),
            sse_frame_end(b"\n\n\r\n\r\n"),
        ],
        [
            Some(11),
            Some(13),
            None,
            Some(11),
            Some(13),
            Some(4),
            Some(2)
        ]
    );
}

#[test]
fn upstream_event_limit_applies_to_complete_and_fragmented_data() {
    for chunks in [
        vec![&b"data: abc\n\n"[..]],
        vec![&b"data: "[..], &b"abc\n\n"[..]],
    ] {
        let mut small = SseEventDecoder::with_max_event_bytes(8);
        let mut exact = SseEventDecoder::with_max_event_bytes(9);
        for chunk in &chunks[..chunks.len() - 1] {
            assert!(small.push(chunk).unwrap().is_empty());
            assert!(exact.push(chunk).unwrap().is_empty());
        }
        let last = chunks.last().unwrap();
        assert!(matches!(
            small.push(last),
            Err(SseError::BufferExceeded { max_bytes: 8 })
        ));
        assert_eq!(exact.push(last).unwrap()[0].data, "abc");
        assert_eq!(exact.push(b"data: def\n\n").unwrap()[0].data, "def");
    }
}
