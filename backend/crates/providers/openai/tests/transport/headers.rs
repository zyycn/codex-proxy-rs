//! 验证 Codex HTTP 与 WebSocket 的请求身份、头部顺序与脱敏

use provider_openai::transport::websocket::CodexWebSocketConnection;
use serde_json::Value;

use super::*;

#[test]
fn websocket_connection_should_preserve_endpoint_and_header_order() {
    let connection = CodexWebSocketConnection::new(
        "wss://chatgpt.com/backend-api/codex",
        vec![
            ("authorization".to_owned(), "Bearer token".to_owned()),
            ("user-agent".to_owned(), "Codex Desktop/test".to_owned()),
        ],
    );

    assert_eq!(
        (
            connection.endpoint(),
            connection.opening_audit_snapshot().header_order,
        ),
        (
            "wss://chatgpt.com/backend-api/codex",
            vec!["authorization".to_owned(), "user-agent".to_owned()],
        )
    );
}

#[test]
fn websocket_connection_should_build_standard_headers_around_business_headers() {
    let connection = CodexWebSocketConnection::responses(
        "https://chatgpt.com/backend-api",
        "test-websocket-key",
        vec![
            (
                "chatgpt-account-id".to_owned(),
                "chatgpt-account".to_owned(),
            ),
            ("authorization".to_owned(), "Bearer access-token".to_owned()),
            ("user-agent".to_owned(), "Codex Desktop/test".to_owned()),
            (
                "openai-beta".to_owned(),
                "responses_websockets=2026-02-06".to_owned(),
            ),
        ],
    );

    assert_eq!(
        connection.opening_audit_snapshot().header_order,
        vec![
            "Host",
            "Connection",
            "Upgrade",
            "Sec-WebSocket-Version",
            "Sec-WebSocket-Key",
            "chatgpt-account-id",
            "authorization",
            "user-agent",
            "openai-beta",
            "sec-websocket-extensions",
        ]
    );
}

#[test]
fn websocket_opening_audit_should_redact_sensitive_headers() {
    let connection = CodexWebSocketConnection::new(
        "wss://chatgpt.com/backend-api/codex/responses?source=audit",
        vec![
            (
                "authorization".to_owned(),
                "Bearer access-secret".to_owned(),
            ),
            ("chatgpt-account-id".to_owned(), "acct-secret".to_owned()),
            ("user-agent".to_owned(), "Codex Desktop/test".to_owned()),
            (
                "x-codex-installation-id".to_owned(),
                "install-secret".to_owned(),
            ),
            ("x-client-request-id".to_owned(), "req-secret".to_owned()),
            (
                "x-codex-turn-metadata".to_owned(),
                "{\"secret\":true}".to_owned(),
            ),
            ("x-oai-attestation".to_owned(), "device-token".to_owned()),
        ],
    );
    let audit = connection.opening_audit_snapshot();

    assert_eq!(
        audit.header_order,
        vec![
            "authorization",
            "chatgpt-account-id",
            "user-agent",
            "x-codex-installation-id",
            "x-client-request-id",
            "x-codex-turn-metadata",
            "x-oai-attestation",
        ]
    );
    assert!(
        audit
            .headers
            .iter()
            .filter(|header| header.name != "user-agent")
            .all(|header| header.value == "<redacted>")
    );
}

#[tokio::test]
async fn cancelled_opening_restores_unknown_fields_without_copying_their_contents() {
    use futures::FutureExt;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        format!("http://{}", listener.local_addr().unwrap()),
        test_wire_profile(),
    );
    let git = json!({"type":"function_call_output","namespace":"agent","name":"codex_git_state",
        "output":r#"<environment_context><git>{"sessionId":"original","appVersion":null}</git></environment_context>"#});
    let mut fields = codex_request_body("model", "be brief", vec![git]);
    fields.insert("stream".into(), json!(false));
    fields.insert("opaque".into(), json!(["x".repeat(4 * 1024 * 1024)]));
    fields.insert("prompt_cache_key".into(), json!("client-cache"));
    fields.insert("session_id".into(), json!("client-session"));
    fields.insert(
        "turnMetadata".into(),
        json!({"thread_id":"top-level","more":true}),
    );
    fields.insert(
        "client_metadata".into(),
        json!({
            "originator":"client", "x-codex-turn-state":"old", "thread_id":"client-thread",
            "turn_metadata":r#"{ "session_id": "nested" }"#, "other": "y".repeat(4 * 1024 * 1024)
        }),
    );
    let mut request = CodexResponsesRequest::from_body(fields);
    request.responses_lite = Some("true".into());
    let original = serde_json::to_vec(request.body()).unwrap();
    let mut context = request_context("cancel-open", Some("account"));
    context.installation_id = Some("installation");
    // 本地监听器不响应握手，在首次等待网络时丢弃 future，测量范围不包含最终帧编码
    let allocations = allocation_counter::measure(|| {
        assert!(
            backend
                .create_response_stream_with_pool_account(&mut request, context, None)
                .now_or_never()
                .is_none()
        );
    });
    assert!(
        allocations.bytes_max < 2 * 1024 * 1024,
        "unexpected allocation: {allocations:?}"
    );
    assert!(serde_json::to_vec(request.body()).unwrap() == original);
}

#[tokio::test]
async fn backend_websocket_should_forward_context_headers_and_preserve_payload_fields() {
    let received_headers = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind header server");
    let address = listener.local_addr().expect("header server address");
    let headers_for_server = Arc::clone(&received_headers);
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept client");
        let mut websocket = accept_codex_test_websocket_with(stream, move |request, response| {
            response.headers_mut().insert(
                "sec-websocket-extensions",
                "permessage-deflate".parse().expect("extension header"),
            );
            *headers_for_server.lock().expect("headers lock") = request
                .headers()
                .iter()
                .map(|(name, value)| {
                    (
                        name.as_str().to_owned(),
                        value.to_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect();
        })
        .await;
        let message = websocket
            .next()
            .await
            .expect("response.create")
            .expect("valid response.create");
        let payload = serde_json::from_str::<serde_json::Value>(
            message.to_text().expect("response.create text"),
        )
        .expect("response.create JSON");
        websocket
            .send(Message::Text(
                completed_websocket_response("resp_ws_security", 1, 1).into(),
            ))
            .await
            .expect("send terminal event");
        payload
    });
    let mut body = codex_request_body("gpt-test", "be brief", Vec::new());
    body.insert("prompt_cache_key".into(), json!("client-thread"));
    let mut request = encode_request_with_headers(
        body,
        &[
            ("x-codex-beta-features", "feature-a"),
            ("x-responsesapi-include-timing-metrics", "true"),
        ],
    );
    request.use_websocket = true;
    request.turn_state = Some("turn-state".to_owned());
    request.responses_lite = Some("true".to_owned());
    request.memgen_request = Some("true".to_owned());
    request.set_client_metadata(Some(json!({
        "safe": "yes",
        "x-openai-subagent": "future_codex_mode",
        "ignored_non_string": 42
    })));
    let backend = CodexBackendClient::new(
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("HTTP client"),
        format!("http://{address}"),
        test_wire_profile(),
    )
    .with_websocket_pool(Arc::new(CodexWebSocketPool::new(Duration::from_mins(1))));

    let response = backend
        .create_response(
            &request,
            CodexRequestContext {
                response_control: None,
                trace: None,
                authorization: "Bearer access-token",
                account_id: Some("chatgpt-account"),
                request_id: "req_ws_security",
                turn_state: Some("turn-state"),
                turn_metadata: Some("{\"thread_source\":\"subagent\"}"),
                version: Some("26.318.11754"),
                codex_window_id: Some("cw_derived"),
                parent_thread_id: Some("parent-456"),
                cookie_header: None,
                installation_id: Some("install-123"),
                correlation_scope: None,
                session_id: Some("cp_derived"),
                thread_id: None,
                client_request_id: None,
                account_selection: Default::default(),
            },
        )
        .await
        .expect("websocket response");
    let payload = server.await.expect("header server task");

    assert!(response.body.contains("resp_ws_security"));
    assert_ne!(payload["prompt_cache_key"], "client-thread");
    assert_eq!(
        hex::decode(payload["prompt_cache_key"].as_str().unwrap())
            .unwrap()
            .len(),
        32
    );
    let metadata = payload["client_metadata"]
        .as_object()
        .expect("client metadata");
    assert_eq!(
        metadata.get("ws_request_header_x_openai_internal_codex_responses_lite"),
        Some(&json!("true"))
    );
    assert!(
        metadata
            .get("x-codex-ws-stream-request-start-ms")
            .and_then(Value::as_str)
            .is_some_and(|value| value.parse::<u128>().is_ok_and(|value| value > 0))
    );
    assert_eq!(metadata["x-codex-turn-state"], "turn-state");
    let headers = received_headers.lock().expect("headers lock");
    for (name, expected) in [
        ("x-codex-installation-id", "install-123"),
        ("x-client-request-id", "cp_derived"),
        ("openai-beta", "responses_websockets=2026-02-06"),
        ("x-codex-turn-metadata", "{\"thread_source\":\"subagent\"}"),
        ("x-codex-beta-features", "feature-a"),
        ("x-responsesapi-include-timing-metrics", "true"),
        ("version", "1.2.3"),
        ("x-codex-window-id", "cw_derived"),
        ("x-codex-parent-thread-id", "parent-456"),
        ("x-openai-subagent", "future_codex_mode"),
        ("x-openai-memgen-request", "true"),
        ("session-id", "cp_derived"),
    ] {
        let value = &headers.iter().find(|(header, _)| header == name).unwrap().1;
        if matches!(
            name,
            "session-id" | "x-client-request-id" | "x-codex-window-id" | "x-codex-parent-thread-id"
        ) {
            assert_ne!(value, expected);
            assert_eq!(hex::decode(value).unwrap().len(), 32);
        } else {
            assert_eq!(value, expected);
        }
    }
    for forbidden in [
        "x-codex-turn-state",
        "x-openai-internal-codex-residency",
        "accept",
        "content-type",
        "session_id",
        "thread-id",
        "x-openai-internal-codex-responses-lite",
    ] {
        assert!(headers.iter().all(|(header, _)| header != forbidden));
    }
}

#[tokio::test]
async fn backend_http_should_send_codex_context_without_browser_headers() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind HTTP header server");
    let address = listener.local_addr().expect("HTTP header server address");
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept HTTP client");
        let request = read_http_request(&mut stream).await;
        write_completed_sse_response(&mut stream).await;
        request
    });
    let mut body = codex_request_body("gpt-test", "", Vec::new());
    body.insert("betaFeatures".into(), json!("body-beta"));
    body.insert("includeTimingMetrics".into(), json!("body-timing"));
    let mut request = encode_request_with_headers(
        body,
        &[
            ("x-codex-beta-features", "beta-a"),
            ("x-codex-exclude", "tools"),
            ("x-codex-exclude-stream-fields", "delta.sequence_number"),
            ("x-responsesapi-include-timing-metrics", "true"),
            ("x-extra", "first"),
            ("x-extra", "second"),
        ],
    );
    request.force_http_sse = true;
    request.turn_metadata = Some("turn-meta".to_owned());
    request.responses_lite = Some("true".to_owned());
    request.version = Some("26.707.51957".to_owned());
    request.codex_window_id = Some("cw_1".to_owned());
    request.parent_thread_id = Some("parent-1".to_owned());
    let profile = test_wire_profile();
    let profile_snapshot = profile.snapshot();
    let expected_user_agent = profile_snapshot.user_agent();
    let expected_core_version = profile_snapshot.codex_version;
    let client = CodexBackendClient::new(
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("HTTP client"),
        format!("http://{address}"),
        profile,
    );

    client
        .create_response(
            &request,
            CodexRequestContext {
                response_control: None,
                trace: None,
                authorization: "Bearer access-token",
                account_id: Some("chatgpt-account"),
                request_id: "req_order",
                turn_state: Some("turn-state"),
                turn_metadata: request.turn_metadata.as_deref(),
                version: request.version.as_deref(),
                codex_window_id: request.codex_window_id.as_deref(),
                parent_thread_id: request.parent_thread_id.as_deref(),
                cookie_header: Some("cf_clearance=old"),
                installation_id: Some("3b11bc82-c666-417d-b9ff-2a34fd040385"),
                correlation_scope: None,
                session_id: Some("session-1"),
                thread_id: Some("thread-1"),
                client_request_id: None,
                account_selection: Default::default(),
            },
        )
        .await
        .expect("HTTP response");

    let raw_request = server.await.expect("HTTP header server task");
    let header_names = read_header_names(&raw_request);
    assert_eq!(
        (
            read_header_value(&raw_request, "authorization"),
            read_header_value(&raw_request, "chatgpt-account-id"),
            read_header_value(&raw_request, "originator"),
            read_header_value(&raw_request, "user-agent"),
            read_header_value(&raw_request, "accept"),
            read_header_value(&raw_request, "x-openai-internal-codex-residency"),
            read_header_value(&raw_request, "x-client-request-id"),
            read_header_value(&raw_request, "x-codex-turn-state"),
        ),
        (
            Some("Bearer access-token"),
            Some("chatgpt-account"),
            Some("codex_cli_rs"),
            Some(expected_user_agent.as_str()),
            Some("text/event-stream"),
            None,
            read_header_value(&raw_request, "thread-id"),
            Some("turn-state"),
        )
    );
    assert_eq!(
        read_header_value(&raw_request, "version"),
        Some(expected_core_version.as_str())
    );
    let scoped_session = read_header_value(&raw_request, "session-id").unwrap();
    assert_ne!(scoped_session, "session-1");
    assert_eq!(hex::decode(scoped_session).unwrap().len(), 32);
    assert_eq!(
        read_header_value(&raw_request, "x-codex-installation-id"),
        Some("3b11bc82-c666-417d-b9ff-2a34fd040385")
    );
    let expected_names = [
        "version",
        "x-codex-exclude-stream-fields",
        "x-codex-exclude",
        "x-codex-beta-features",
        "x-codex-turn-state",
        "x-codex-window-id",
        "x-codex-turn-metadata",
        "x-codex-parent-thread-id",
        "x-openai-internal-codex-responses-lite",
        "x-codex-routing-hint",
        "x-codex-installation-id",
        "x-client-request-id",
        "session-id",
        "thread-id",
        "accept",
        "content-encoding",
        "content-type",
        "authorization",
        "chatgpt-account-id",
        "originator",
        "user-agent",
        "cookie",
        "x-responsesapi-include-timing-metrics",
        "x-extra",
        "x-extra",
        "accept-encoding",
        "host",
        "content-length",
    ];
    assert_eq!(header_names, expected_names);
    assert!(raw_request.contains("x-extra: first\r\nx-extra: second\r\n"));
    for forbidden in [
        "x-openai-internal-codex-residency",
        "sec-ch-ua",
        "sec-ch-ua-mobile",
        "sec-ch-ua-platform",
        "accept-language",
        "sec-fetch-site",
        "sec-fetch-mode",
        "sec-fetch-dest",
        "openai-beta",
    ] {
        assert!(header_names.iter().all(|name| name != forbidden));
    }
}

#[tokio::test]
async fn backend_http_should_ignore_unrepresentable_protocol_headers_without_blocking_body() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind HTTP header server");
    let address = listener.local_addr().expect("HTTP header server address");
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept HTTP client");
        let request = read_http_request(&mut stream).await;
        write_completed_sse_response(&mut stream).await;
        request
    });
    let mut request = codex_request("gpt-test", "", Vec::new());
    request.force_http_sse = true;
    request.turn_state = Some("opaque\nturn-state".to_owned());
    request.turn_metadata = Some("opaque\nturn-metadata".to_owned());
    request.responses_lite = Some("opaque\nresponses-lite".to_owned());
    request.memgen_request = Some("opaque\nmemgen".to_owned());
    request.set_client_metadata(Some(json!({
        "x-openai-subagent": "opaque\nsubagent",
        "future": "preserved"
    })));
    let original_metadata = request.client_metadata().cloned();
    let client = CodexBackendClient::new(
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("HTTP client"),
        format!("http://{address}"),
        test_wire_profile(),
    );

    client
        .create_response(
            &request,
            CodexRequestContext {
                response_control: None,
                trace: None,
                client_request_id: Some("opaque\nclient-request-id"),
                session_id: Some("opaque\nsession"),
                thread_id: Some("opaque\nthread"),
                codex_window_id: Some("opaque\nwindow"),
                parent_thread_id: Some("opaque\nparent"),
                version: Some("opaque\nversion"),
                turn_state: request.turn_state.as_deref(),
                turn_metadata: request.turn_metadata.as_deref(),
                ..request_context("req_protocol_fallback", Some("chatgpt-account"))
            },
        )
        .await
        .expect("invalid optional projections must not block the request");

    let raw_request = server.await.expect("HTTP header server task");
    assert_eq!(
        read_header_value(&raw_request, "x-client-request-id"),
        Some("req_protocol_fallback")
    );
    assert_eq!(read_header_value(&raw_request, "version"), Some("1.2.3"));
    for omitted in [
        "session-id",
        "thread-id",
        "x-codex-window-id",
        "x-codex-turn-state",
        "x-codex-turn-metadata",
        "x-codex-beta-features",
        "x-responsesapi-include-timing-metrics",
        "x-codex-parent-thread-id",
        "x-openai-subagent",
        "x-openai-internal-codex-responses-lite",
        "x-openai-memgen-request",
    ] {
        assert!(read_header_value(&raw_request, omitted).is_none());
    }
    assert_eq!(request.client_metadata(), original_metadata.as_ref());
}

#[tokio::test]
async fn backend_http_should_zstd_compress_codex_responses_request_body() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind zstd HTTP server");
    let address = listener.local_addr().expect("zstd HTTP server address");
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept zstd HTTP client");
        let request = read_http_request_with_body(&mut stream).await;
        write_completed_sse_response(&mut stream).await;
        request
    });
    let mut request = codex_request("gpt-test", "compress me", Vec::new());
    request.force_http_sse = true;
    let client = CodexBackendClient::new(
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("HTTP client"),
        format!("http://{address}"),
        test_wire_profile(),
    );

    client
        .create_response(
            &request,
            request_context("req_zstd_compress", Some("acct-zstd")),
        )
        .await
        .expect("zstd compressed response");

    let raw = server.await.expect("zstd HTTP server task");
    let separator = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP head/body separator");
    let (head, body) = raw.split_at(separator);
    let body = &body[4..];
    let head = std::str::from_utf8(head).expect("HTTP head is UTF-8");
    assert_eq!(read_header_value(head, "content-encoding"), Some("zstd"));
    assert_eq!(
        read_header_value(head, "accept-encoding"),
        Some("zstd,gzip")
    );
    assert_eq!(read_header_value(head, "x-codex-exclude"), None);
    assert_eq!(
        read_header_value(head, "x-codex-exclude-stream-fields"),
        None
    );
    assert_eq!(
        read_header_value(head, "content-type"),
        Some("application/json")
    );
    let decompressed =
        zstd::stream::decode_all(std::io::Cursor::new(body)).expect("zstd body should decode");
    let json: serde_json::Value =
        serde_json::from_slice(&decompressed).expect("decompressed body should be valid JSON");
    assert_eq!(json["model"], "gpt-test");
    assert_eq!(json["instructions"], "compress me");
}

#[test]
fn queued_compression_yields_to_cancellation_and_releases_capacity() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_request_with_body(&mut stream).await;
            write_completed_sse_response(&mut stream).await;
            request
        });
        let mut body = codex_request_body(
            "gpt-test",
            "compress after cancellation",
            vec![json!({
                "role":"user",
                "content":[{"type":"input_text","prompt_cache_breakpoint":null,"text":"hello"}],
                "extension":{"untouched":true}
            })],
        );
        body.insert("tools".into(), json!([{"type":"function","name":"echo"}]));
        body.insert(
            "future_extension".into(),
            json!({"nested":[1,"preserve",null]}),
        );
        let original = serde_json::to_vec(&body).unwrap();
        let mut request = CodexResponsesRequest::from_body(body);
        request.force_http_sse = true;
        let client = CodexBackendClient::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            format!("http://{address}"),
            test_wire_profile(),
        );

        // 占满 blocking pool，只有真正让出 reactor 的压缩任务才能被此定时器取消
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            let _ = wait.recv();
        });
        ready.await.unwrap();
        assert!(
            timeout(
                Duration::from_millis(50),
                client.create_response_stream_with_pool_account(
                    &mut request,
                    request_context("req_cancel_compression", None),
                    None,
                ),
            )
            .await
            .is_err()
        );
        assert_eq!(serde_json::to_vec(request.body()).unwrap(), original);
        assert!(
            !server.is_finished(),
            "cancelled preparation must not send upstream"
        );
        drop(release);
        blocker.await.unwrap();

        let response = timeout(
            Duration::from_secs(5),
            client.create_response_stream_with_pool_account(
                &mut request,
                request_context("req_after_compression_cancel", None),
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        collect_backend_response(response, Instant::now())
            .await
            .unwrap();
        assert_eq!(serde_json::to_vec(request.body()).unwrap(), original);
        let raw = server.await.unwrap();
        let separator = raw.windows(4).position(|part| part == b"\r\n\r\n").unwrap();
        let body = zstd::stream::decode_all(&raw[separator + 4..]).unwrap();
        let mut expected = request.body().clone();
        expected.insert("stream".into(), json!(true));
        expected["input"][0]["content"][0]
            .as_object_mut()
            .unwrap()
            .shift_remove("prompt_cache_breakpoint");
        assert_eq!(body, serde_json::to_vec(&expected).unwrap());
    });
}

#[tokio::test]
async fn backend_http_should_force_upstream_sse_for_non_streaming_client_request() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind non-streaming HTTP server");
    let address = listener
        .local_addr()
        .expect("non-streaming HTTP server address");
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept HTTP client");
        let request = read_http_request_with_body(&mut stream).await;
        write_completed_sse_response(&mut stream).await;
        request
    });
    let mut request = CodexResponsesRequest::from_body(
        json!({
            "model": "gpt-test",
            "instructions": "collect this response",
            "input": [],
            "stream": false
        })
        .as_object()
        .expect("request body")
        .clone(),
    );
    request.force_http_sse = true;
    assert!(
        !request.stream(),
        "client-facing preference remains non-streaming"
    );
    let client = CodexBackendClient::new(
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("HTTP client"),
        format!("http://{address}"),
        test_wire_profile(),
    );

    client
        .create_response(
            &request,
            request_context("req_non_streaming_client", Some("acct-non-streaming")),
        )
        .await
        .expect("upstream SSE response");

    let raw = server.await.expect("non-streaming HTTP server task");
    let separator = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP head/body separator");
    let compressed_body = &raw[separator + 4..];
    let decompressed = zstd::stream::decode_all(std::io::Cursor::new(compressed_body))
        .expect("zstd body should decode");
    let json: serde_json::Value =
        serde_json::from_slice(&decompressed).expect("decompressed body should be valid JSON");
    assert_eq!(json["stream"], true);
    assert!(
        !request.stream(),
        "upstream normalization must not mutate local metadata"
    );
}

#[tokio::test]
async fn websocket_should_keep_an_exact_chain_while_new_connections_adopt_the_latest_codex_core_wire_profile()
 {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind profile server");
    let address = listener.local_addr().expect("profile server address");
    let server = tokio::spawn(async move {
        let (first_stream, _) = listener.accept().await.expect("first websocket");
        let mut first_user_agent = String::new();
        let mut first_version = String::new();
        let mut first = accept_codex_test_websocket_with(first_stream, |request, _response| {
            first_version = request.headers()["version"]
                .to_str()
                .expect("Core version")
                .to_owned();
            assert!(!request.headers().contains_key("accept"));
            assert!(!request.headers().contains_key("content-type"));
            first_user_agent = request
                .headers()
                .get("user-agent")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
        })
        .await;
        let _ = first
            .next()
            .await
            .expect("first response.create")
            .expect("valid first response.create");
        first
            .send(Message::Text(
                completed_websocket_response("resp_profile_first", 1, 1).into(),
            ))
            .await
            .expect("first response.completed");

        let _ = timeout(Duration::from_secs(2), first.next())
            .await
            .expect("exact continuation should keep the original websocket")
            .expect("continuation response.create")
            .expect("valid continuation response.create");
        first
            .send(Message::Text(
                completed_websocket_response("resp_profile_continued", 1, 1).into(),
            ))
            .await
            .expect("continuation response.completed");

        let (second_stream, _) = timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("new chain should use a new wire profile connection")
            .expect("second websocket");
        let mut second_user_agent = String::new();
        let mut second_version = String::new();
        let mut second = accept_codex_test_websocket_with(second_stream, |request, _response| {
            second_version = request.headers()["version"]
                .to_str()
                .expect("Core version")
                .to_owned();
            assert!(!request.headers().contains_key("accept"));
            assert!(!request.headers().contains_key("content-type"));
            second_user_agent = request
                .headers()
                .get("user-agent")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
        })
        .await;
        let _ = second
            .next()
            .await
            .expect("second response.create")
            .expect("valid second response.create");
        second
            .send(Message::Text(
                completed_websocket_response("resp_profile_second", 1, 1).into(),
            ))
            .await
            .expect("second response.completed");

        (
            first_user_agent,
            second_user_agent,
            first_version,
            second_version,
        )
    });

    let profile = test_wire_profile();
    let pool = Arc::new(CodexWebSocketPool::new(Duration::from_mins(1)));
    let client = CodexBackendClient::new(
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("HTTP client"),
        format!("http://{address}"),
        profile.clone(),
    )
    .with_websocket_pool(pool);
    let mut request = codex_request("gpt-test", "", Vec::new());
    request.use_websocket = true;
    request.local_conversation_id = Some("profile-rotation".to_owned());

    client
        .create_response(
            &request,
            request_context("req_profile_first", Some("acct-profile")),
        )
        .await
        .expect("first response");
    profile.update_bundled_release(&CodexBundledReleaseProfile {
        codex_version: "1.2.4".to_owned(),
        desktop_version: "26.999.10000".to_owned(),
        desktop_build: "124".to_owned(),
        chromium_major: None,
        verified_at: Utc::now(),
    });

    let mut continuation = request.clone();
    continuation.set_previous_response_id(Some("resp_profile_first".to_owned()));
    continuation.previous_response_scope = Some(PreviousResponseScope::ConnectionLocal);
    client
        .create_response(
            &continuation,
            request_context("req_profile_continued", Some("acct-profile")),
        )
        .await
        .expect("continued response");
    client
        .create_response(
            &request,
            request_context("req_profile_second", Some("acct-profile")),
        )
        .await
        .expect("second response");

    let (first_user_agent, second_user_agent, first_version, second_version) =
        server.await.expect("profile server task");
    assert!(first_user_agent.contains("1.2.3"));
    assert!(second_user_agent.contains("1.2.4"));
    assert!(second_user_agent.contains("26.999.10000"));
    assert_eq!(first_version, "1.2.3");
    assert_eq!(second_version, "1.2.4");
    assert_ne!(first_user_agent, second_user_agent);
}

#[tokio::test]
async fn custom_core_version_change_reconnects_new_chains_and_keeps_exact_continuations() {
    assert_custom_profile_rotation("custom-agent", "1.2.4").await;
}

#[tokio::test]
async fn exact_websocket_continuation_uses_the_current_request_originator() {
    assert_custom_profile_rotation("another-agent", "1.2.3").await;
}

async fn assert_custom_profile_rotation(originator: &'static str, version: &'static str) {
    use gateway_core::account::OpaqueProviderData;
    use provider_openai::profile::identity::RequestProfileSelection;

    const USER_AGENT: &str = "Custom Agent/test";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut first = accept_codex_test_websocket_with(stream, |request, _response| {
            assert_eq!(request.headers()["user-agent"], USER_AGENT);
            assert_eq!(request.headers()["originator"], "custom-agent");
            assert_eq!(request.headers()["version"], "1.2.3");
        })
        .await;
        for (response_id, expected) in [
            ("resp_custom_first", "custom-agent"),
            ("resp_custom_continued", originator),
        ] {
            let frame = timeout(Duration::from_secs(2), first.next())
                .await
                .expect("exact continuation uses the original connection")
                .unwrap()
                .unwrap();
            let body: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            assert_eq!(body["client_metadata"]["originator"], expected);
            first
                .send(Message::Text(
                    completed_websocket_response(response_id, 1, 1).into(),
                ))
                .await
                .unwrap();
        }
        let (stream, _) = timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("a profile change requires a new connection for a new chain")
            .unwrap();
        let mut second = accept_codex_test_websocket_with(stream, |request, _response| {
            assert_eq!(request.headers()["user-agent"], USER_AGENT);
            assert_eq!(request.headers()["originator"], originator);
            assert_eq!(request.headers()["version"], version);
        })
        .await;
        let frame = second.next().await.unwrap().unwrap();
        let body: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(body["client_metadata"]["originator"], originator);
        second
            .send(Message::Text(
                completed_websocket_response("resp_custom_second", 1, 1).into(),
            ))
            .await
            .unwrap();
    });

    let state = test_wire_profile();
    let client = CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        format!("http://{address}"),
        state.clone(),
    )
    .with_websocket_pool(Arc::new(CodexWebSocketPool::new(Duration::from_mins(1))));
    let with_profile = |originator: &str, version: &str| {
        let configuration = json!({
            "mode": "custom",
            "userAgent": USER_AGENT,
            "originator": originator,
            "codexVersion": version,
        });
        let profile = RequestProfileSelection::parse(&OpaqueProviderData::new(
            configuration.as_object().unwrap().clone(),
        ))
        .unwrap()
        .resolve(&state)
        .unwrap();
        client.clone().with_request_profile(profile)
    };
    let mut request = codex_request("gpt-test", "", Vec::new());
    request.use_websocket = true;
    request.set_client_metadata(Some(json!({"originator":"codex_exec"})));
    request.local_conversation_id = Some("custom-profile-rotation".to_owned());
    let context = request_context("req_custom_profile", Some("acct-custom-profile"));
    with_profile("custom-agent", "1.2.3")
        .create_response(&request, context)
        .await
        .unwrap();
    let updated = with_profile(originator, version);
    let mut continuation = request.clone();
    continuation.set_previous_response_id(Some("resp_custom_first".to_owned()));
    continuation.previous_response_scope = Some(PreviousResponseScope::ConnectionLocal);
    updated
        .create_response(&continuation, context)
        .await
        .unwrap();
    updated.create_response(&request, context).await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn concurrent_request_profiles_emit_independent_http_identities() {
    use provider_openai::profile::selection::{ClientKind, ClientPlatform, ClientProfileSelection};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut handlers = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            handlers.push(tokio::spawn(async move {
                let request = read_http_request(&mut stream).await;
                write_completed_sse_response(&mut stream).await;
                request
            }));
        }
        let mut requests = Vec::new();
        for handler in handlers {
            requests.push(handler.await.unwrap());
        }
        requests
    });
    let state = provider_openai::profile::CodexWireProfileState::new(Default::default());
    let desktop = ClientProfileSelection::default().resolve(&state).unwrap();
    let cli = ClientProfileSelection {
        client: ClientKind::Cli,
        platform: ClientPlatform::Linux,
        ..Default::default()
    }
    .resolve(&state)
    .unwrap();
    let client = CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        format!("http://{address}"),
        state.clone(),
    );
    let desktop_client = client.clone().with_request_profile(desktop.clone());
    let cli_client = client.with_request_profile(cli.clone());
    state.update_bundled_release(&CodexBundledReleaseProfile {
        codex_version: "0.999.0".into(),
        desktop_version: "99.1.1".into(),
        desktop_build: "99999".into(),
        chromium_major: None,
        verified_at: Utc::now(),
    });
    let mut request = codex_request("gpt-test", "", Vec::new());
    request.force_http_sse = true;
    let (first, second) = tokio::join!(
        desktop_client.create_response(
            &request,
            request_context("req_desktop", Some("acct_desktop"))
        ),
        cli_client.create_response(&request, request_context("req_cli", Some("acct_cli")))
    );
    first.unwrap();
    second.unwrap();
    let requests = server.await.unwrap();
    for expected in [desktop, cli] {
        let actual = requests
            .iter()
            .find(|request| {
                read_header_value(request, "originator") == Some(expected.originator.as_str())
            })
            .unwrap();
        assert_eq!(
            read_header_value(actual, "user-agent"),
            Some(expected.user_agent().as_str())
        );
        assert_eq!(
            read_header_value(actual, "version"),
            Some(expected.codex_version.as_str())
        );
    }
}

#[tokio::test]
async fn tui_and_exec_send_the_same_complete_identity_over_http_and_websocket() {
    use provider_openai::profile::selection::{
        CliEntry, ClientKind, ClientPlatform, ClientProfileSelection, VersionMode,
    };
    for (entry, name) in [(CliEntry::Tui, "codex-tui"), (CliEntry::Exec, "codex_exec")] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let expected =
            format!("{name}/0.157.0 (Alpine Linux 3.24.1; x86_64) unknown ({name}; 0.157.0)");
        let server = tokio::spawn(async move {
            let (mut http, _) = listener.accept().await.unwrap();
            let headers = read_http_request(&mut http).await;
            assert_eq!(
                read_header_value(&headers, "user-agent"),
                Some(expected.as_str())
            );
            assert_eq!(read_header_value(&headers, "originator"), Some(name));
            assert_eq!(read_header_value(&headers, "version"), Some("0.157.0"));
            write_completed_sse_response(&mut http).await;
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_codex_test_websocket_with(stream, |request, _| {
                assert_eq!(request.headers()["user-agent"], expected);
                assert_eq!(request.headers()["originator"], name);
                assert_eq!(request.headers()["version"], "0.157.0");
            })
            .await;
            ws.next().await.unwrap().unwrap();
            ws.send(Message::Text(
                completed_websocket_response("resp_cli_entry", 1, 1).into(),
            ))
            .await
            .unwrap();
        });
        let state = provider_openai::profile::CodexWireProfileState::new(Default::default());
        let profile = ClientProfileSelection {
            client: ClientKind::Cli,
            platform: ClientPlatform::Linux,
            cli_entry: Some(entry),
            os_type: Some("Alpine Linux".into()),
            os_version: Some("3.24.1".into()),
            version_mode: VersionMode::Fixed,
            codex_version: Some("0.157.0".into()),
            ..Default::default()
        }
        .resolve(&state)
        .unwrap();
        let client = CodexBackendClient::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            format!("http://{address}"),
            state,
        )
        .with_request_profile(profile);
        let mut request = codex_request("gpt-test", "", Vec::new());
        request.force_http_sse = true;
        client
            .create_response(
                &request,
                request_context("req_cli_http", Some("acct-fixture")),
            )
            .await
            .unwrap();
        request.force_http_sse = false;
        request.use_websocket = true;
        client
            .create_response(
                &request,
                request_context("req_cli_ws", Some("acct-fixture")),
            )
            .await
            .unwrap();
        server.await.unwrap();
    }
}
