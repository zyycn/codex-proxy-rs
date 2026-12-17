//! 验证网关特化恢复与普通上游错误透传的边界

use super::precommit::{next_client_event, stream_failure};
use super::*;
use gateway_core::error::TransientRetryPolicy;

#[tokio::test]
async fn server_error_503_stream_recovery_requires_replayable_events() {
    for websocket in [false, true] {
        for blocking_event in [
            None,
            Some(
                json!({"type":"response.output_text.delta","response_id":"resp_503","item_id":"msg_503","output_index":0,"content_index":0,"delta":"hello"}),
            ),
            Some(json!({"type":"response.future","response_id":"resp_503"})),
        ] {
            let replayable = blocking_event.is_none();
            let store = Arc::new(MemoryAccountStore::default());
            create_account(&store, "acct_provider_contract").await;
            let failure = json!({"type":"error","status":503,"error":{"code":"server_error","type":"server_error","message":"You can retry your request."}});
            let mut upstream_events = vec![
                json!({"type":"codex.response.metadata","metadata":{}}),
                json!({"type":"response.created","response":{"id":"resp_503","status":"in_progress","output":[]}}),
                json!({"type":"response.in_progress","response":{"id":"resp_503","status":"in_progress","output":[]}}),
            ];
            if let Some(event) = blocking_event {
                upstream_events.push(event);
            }
            // 元数据仍完整交付，但不能重新开启已被输出或未知事件关闭的重放窗口
            upstream_events.push(json!({
                "type": "response.metadata",
                "response_id": "resp_503",
                "headers": {"x-codex-turn-state": "turn-503"},
                "metadata": {
                    "openai_chatgpt_moderation_metadata": {},
                    "type": "safety_buffering",
                    "use_cases": ["cyber"],
                    "reasons": ["user_risk"],
                    "future": true
                }
            }));
            let mut expected_events = upstream_events.clone();
            expected_events.push(failure.clone());
            let (base, release, server) = if websocket {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base = format!("http://{}", listener.local_addr().unwrap());
                let (release, released) = oneshot::channel();
                let failure = failure.clone();
                let server = tokio::spawn(async move {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut socket = accept_codex_test_websocket(socket).await;
                    socket.next().await.unwrap().unwrap();
                    for event in upstream_events {
                        socket
                            .send(Message::Text(event.to_string().into()))
                            .await
                            .unwrap();
                    }
                    released.await.unwrap();
                    socket
                        .send(Message::Text(failure.to_string().into()))
                        .await
                        .unwrap();
                });
                (base, release, server)
            } else {
                let body = upstream_events
                    .iter()
                    .map(|event| {
                        gateway_protocol::openai::sse::encode_sse_event(
                            event["type"].as_str().unwrap(),
                            &event.to_string(),
                        )
                    })
                    .collect::<String>();
                let (base, release, _, server) = paused_chunked_sse_server(
                    body,
                    gateway_protocol::openai::sse::encode_sse_event("error", &failure.to_string()),
                )
                .await;
                (base, release, server)
            };
            let operation = if websocket {
                capacity_websocket_operation()
            } else {
                http_generate_operation()
            };
            let mut stream = provider_with_base_url(&store, base)
                .execute(
                    planned_request("openai", operation),
                    context("req_server_error_503", CancellationToken::new()),
                )
                .await
                .unwrap();
            // 先确认前导已交付，再发送错误，避免同一 HTTP 块的原子失败绕过交付边界
            let mut events = Vec::new();
            for expected in &expected_events[..expected_events.len() - 1] {
                let event = timeout(Duration::from_secs(1), next_client_event(&mut stream))
                    .await
                    .unwrap();
                assert_eq!(event.wire_event().unwrap().data(), expected);
                events.push(event);
            }
            release.send(()).unwrap();
            let (remaining, mut error) =
                timeout(Duration::from_secs(1), stream_failure(&mut stream))
                    .await
                    .unwrap();
            events.extend(remaining);
            assert_eq!(error.kind(), ProviderErrorKind::Unavailable);
            assert_eq!(error.upstream_status(), Some(503));
            assert_eq!(error.send_state(), UpstreamSendState::Sent);
            assert_eq!(error.replay_is_safe(), replayable);
            if !replayable {
                assert!(error.pre_delivery_retry().is_none());
                assert!(
                    events
                        .iter()
                        .any(|event| event.has_client_event() && !event.is_replayable_prelude())
                );
            } else {
                assert!(!error.retry_is_prohibited());
                assert!(
                    matches!(error.pre_delivery_retry(), Some(PreDeliveryRetry::SameAccountTransientRetry {
                        initial_delay,
                        max_delay,
                        jitter,
                        fallback_to_local_backoff_on_retry_after_exceeded: false,
                        policy: TransientRetryPolicy::RetryThenReturnError,
                    }) if initial_delay == Duration::from_millis(500)
                        && max_delay == Duration::from_secs(2)
                        && jitter >= Duration::from_millis(50)
                        && jitter < Duration::from_millis(250))
                );
                assert!(
                    events
                        .iter()
                        .filter(|event| event.has_client_event())
                        .all(|event| event.is_replayable_prelude())
                );
            }
            assert_eq!(
                serde_json::from_str::<Value>(error.raw_upstream_error().unwrap().as_str())
                    .unwrap(),
                failure
            );
            events.extend(error.take_atomic_client_events());
            assert_eq!(
                events
                    .iter()
                    .filter_map(|event| event.wire_event().map(|wire| wire.data().clone()))
                    .collect::<Vec<_>>(),
                expected_events
            );
            let account = store.account("acct_provider_contract").unwrap();
            assert_eq!(account.credential_state(), CredentialState::Ready);
            assert_eq!(account.quota().access(), QuotaAccessState::Unknown);
            server.await.unwrap();
        }
    }
}

#[tokio::test]
async fn server_error_503_opening_rejections_request_bounded_retry_and_keep_response() {
    for websocket in [false, true] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_provider_contract").await;
        let server = MockServer::start().await;
        let body =
            r#"{ "error":{"code":"server_error","type":"server_error","message":"retry later"} }"#;
        Mock::given(method(if websocket { "GET" } else { "POST" }))
            .and(path("/codex/responses"))
            .respond_with(
                ResponseTemplate::new(503)
                    .insert_header("retry-after", "17")
                    .set_body_string(body),
            )
            .expect(1)
            .mount(&server)
            .await;
        let operation = if websocket {
            capacity_websocket_operation()
        } else {
            http_generate_operation()
        };
        let mut stream = provider_with_base_url(&store, server.uri())
            .execute(
                planned_request("openai", operation),
                context("req_server_error_opening", CancellationToken::new()),
            )
            .await
            .unwrap();
        let (_, error) = stream_failure(&mut stream).await;
        assert!(error.replay_is_safe());
        assert!(!error.retry_is_prohibited());
        assert!(matches!(
            error.pre_delivery_retry(),
            Some(PreDeliveryRetry::SameAccountTransientRetry {
                policy: TransientRetryPolicy::RetryThenReturnError,
                ..
            })
        ));
        assert_eq!(error.retry_after(), Some(Duration::from_secs(17)));
        let response = error.client_visible_upstream_response().unwrap();
        assert_eq!(response.status(), 503);
        assert_eq!(response.body().as_ref(), body.as_bytes());
        server.verify().await;
    }
}

#[tokio::test]
async fn ordinary_http_and_websocket_opening_errors_remain_client_decisions() {
    for websocket in [false, true] {
        for status in [409, 500, 503, 504] {
            let store = Arc::new(MemoryAccountStore::default());
            create_account(&store, "acct_provider_contract").await;
            let server = MockServer::start().await;
            let body = r#"{ "error":{"code":"Vendor.Future.v2","type":"server_error","message":"upstream failed","future":9007199254740993} }"#;
            Mock::given(method(if websocket { "GET" } else { "POST" }))
                .and(path("/codex/responses"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("content-type", "application/json")
                        .insert_header("retry-after", "17")
                        .set_body_string(body),
                )
                .expect(2)
                .mount(&server)
                .await;
            let provider = provider_with_base_url_and_retry_budget(&store, server.uri(), 0);
            // 同一会话的下一次请求仍使用原传输，普通拒绝不污染 WS 回退状态
            for _ in 0..2 {
                let operation = if websocket {
                    capacity_websocket_operation()
                } else {
                    http_generate_operation()
                };
                let mut stream = provider
                    .clone()
                    .execute(
                        planned_request("openai", operation),
                        context("req_passthrough_recovery", CancellationToken::new()),
                    )
                    .await
                    .unwrap();
                let (_, error) = stream_failure(&mut stream).await;
                assert!(
                    error.retry_is_prohibited(),
                    "websocket={websocket}, status={status}"
                );
                assert!(!error.replay_is_safe());
                assert!(error.pre_delivery_retry().is_none());
                let response = error.client_visible_upstream_response().unwrap();
                assert_eq!(response.status(), status);
                assert_eq!(response.body().as_ref(), body.as_bytes());
                assert!(response.headers().iter().any(
                    |header| header.name() == "retry-after" && header.value().as_ref() == b"17"
                ));
            }
            server.verify().await;
        }
    }
}

#[tokio::test]
async fn ordinary_stream_failures_preserve_original_events_without_proxy_retry() {
    for websocket in [false, true] {
        for code in ["server_error", "Vendor.Future.v2"] {
            let store = Arc::new(MemoryAccountStore::default());
            create_account(&store, "acct_provider_contract").await;
            let created = json!({"type":"response.created","response":{"id":"resp_failure","status":"in_progress","output":[]}});
            let failed = json!({"type":"response.failed","response":{"id":"resp_failure","status":"failed","output":[],"error":{"code":code,"type":"server_error","message":"original failure","headers":{"Retry-After":"17"},"future":{"keep":true}}}});
            let expected = vec![created.clone(), failed.clone()];
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                if websocket {
                    let mut socket = accept_codex_test_websocket(socket).await;
                    socket.next().await.unwrap().unwrap();
                    for event in [created, failed] {
                        socket
                            .send(Message::Text(event.to_string().into()))
                            .await
                            .unwrap();
                    }
                } else {
                    read_http_request(&mut socket).await;
                    let body = [created, failed]
                        .iter()
                        .map(|event| {
                            gateway_protocol::openai::sse::encode_sse_event(
                                event["type"].as_str().unwrap(),
                                &event.to_string(),
                            )
                        })
                        .collect::<String>();
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                }
            });
            let operation = if websocket {
                capacity_websocket_operation()
            } else {
                http_generate_operation()
            };
            let mut stream = provider_with_base_url(&store, base)
                .execute(
                    planned_request("openai", operation),
                    context("req_stream_passthrough", CancellationToken::new()),
                )
                .await
                .unwrap();
            let (mut events, mut error) = stream_failure(&mut stream).await;
            assert!(
                events
                    .iter()
                    .filter(|event| event.has_client_event())
                    .all(|event| event.is_replayable_prelude())
            );
            assert!(error.retry_is_prohibited());
            assert!(error.pre_delivery_retry().is_none());
            assert_eq!(error.retry_after(), Some(Duration::from_secs(17)));
            events.extend(error.take_atomic_client_events());
            let atomic = events;
            assert_eq!(
                atomic
                    .iter()
                    .filter_map(|event| event.wire_event().map(|wire| wire.data().clone()))
                    .collect::<Vec<_>>(),
                expected
            );
            server.await.unwrap();
        }
    }
}

#[cfg(target_os = "linux")]
mod native_tls {
    use super::*;

    fn run_isolated_default_tls() -> bool {
        const CHILD: &str = "CPR_TEST_NATIVE_TLS_RECOVERY";
        if std::env::var_os(CHILD).is_some() {
            return false;
        }
        // Cargo 的 SSL_CERT_FILE 会选择 rustls；只在子进程中固定默认 native TLS 路径
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(CHILD, "1")
            .env_remove(provider_openai::transport::tls::CODEX_CA_CERT_ENV)
            .env_remove(provider_openai::transport::tls::SSL_CERT_FILE_ENV)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        true
    }

    async fn failure_at(base: String) -> gateway_core::error::ProviderError {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_provider_contract").await;
        let mut stream = provider_with_base_url(&store, base)
            .execute(
                planned_request("openai", http_generate_operation()),
                context("req_tls_recovery", CancellationToken::new()),
            )
            .await
            .unwrap();
        let (_, error) = timeout(Duration::from_secs(5), stream_failure(&mut stream))
            .await
            .unwrap();
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        error
    }

    enum HandshakeFailure {
        Eof,
        Reset,
        Alert,
    }

    async fn rejected_handshake(failure: HandshakeFailure) -> gateway_core::error::ProviderError {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!(
            "https://localhost:{}",
            listener.local_addr().unwrap().port()
        );
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut header = [0_u8; 5];
            socket.read_exact(&mut header).await.unwrap();
            assert_eq!(header[0], 22);
            let mut hello = vec![0; usize::from(u16::from_be_bytes([header[3], header[4]]))];
            socket.read_exact(&mut hello).await.unwrap();
            // 读完 ClientHello 再断开，确保故障发生在 TLS 握手期间
            match failure {
                HandshakeFailure::Eof => socket.shutdown().await.unwrap(),
                HandshakeFailure::Reset => socket.set_zero_linger().unwrap(),
                HandshakeFailure::Alert => {
                    socket.write_all(&[21, 3, 3, 0, 2, 2, 40]).await.unwrap();
                    socket.shutdown().await.unwrap();
                }
            }
        });
        let error = failure_at(base).await;
        server.await.unwrap();
        error
    }

    #[tokio::test]
    async fn handshake_eof_requests_bounded_same_account_connection_recovery() {
        if run_isolated_default_tls() {
            return;
        }
        let error = rejected_handshake(HandshakeFailure::Eof).await;
        assert!(error.error_details().unwrap().contains("unexpected EOF"));
        assert_eq!(
            error.pre_delivery_retry(),
            Some(PreDeliveryRetry::SameAccountConnectionRetry {
                transport: AttemptTransport::Fallback
            })
        );
    }

    #[tokio::test]
    async fn handshake_reset_requests_bounded_same_account_connection_recovery() {
        if run_isolated_default_tls() {
            return;
        }
        let error = rejected_handshake(HandshakeFailure::Reset).await;
        assert_eq!(error.diagnostic().unwrap().code(), Some("tcp_reset"));
        assert_eq!(
            error.pre_delivery_retry(),
            Some(PreDeliveryRetry::SameAccountConnectionRetry {
                transport: AttemptTransport::Fallback
            })
        );
    }

    #[tokio::test]
    async fn handshake_alert_does_not_request_connection_recovery() {
        if run_isolated_default_tls() {
            return;
        }
        let error = rejected_handshake(HandshakeFailure::Alert).await;
        assert!(error.error_details().unwrap().contains("handshake failure"));
        assert!(error.pre_delivery_retry().is_none());
    }

    #[tokio::test]
    async fn untrusted_certificate_does_not_request_connection_recovery() {
        if run_isolated_default_tls() {
            return;
        }
        use openssl::{
            asn1::Asn1Time,
            hash::MessageDigest,
            pkey::PKey,
            rsa::Rsa,
            ssl::{SslAcceptor, SslMethod},
            x509::{X509, X509NameBuilder},
        };
        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "localhost").unwrap();
        let name = name.build();
        let mut certificate = X509::builder().unwrap();
        certificate.set_version(2).unwrap();
        certificate.set_subject_name(&name).unwrap();
        certificate.set_issuer_name(&name).unwrap();
        certificate.set_pubkey(&key).unwrap();
        certificate
            .set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        certificate
            .set_not_after(&Asn1Time::days_from_now(1).unwrap())
            .unwrap();
        certificate.sign(&key, MessageDigest::sha256()).unwrap();
        let mut acceptor = SslAcceptor::mozilla_intermediate(SslMethod::tls()).unwrap();
        acceptor.set_private_key(&key).unwrap();
        acceptor.set_certificate(&certificate.build()).unwrap();
        let acceptor = acceptor.build();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!(
            "https://localhost:{}",
            listener.local_addr().unwrap().port()
        );
        let server = tokio::task::spawn_blocking(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            assert!(acceptor.accept(socket).is_err());
        });
        let error = failure_at(base).await;
        assert!(
            error
                .error_details()
                .unwrap()
                .contains("certificate verify failed")
        );
        assert!(error.pre_delivery_retry().is_none());
        server.await.unwrap();
    }
}

fn overload_event(no_more_retry: bool) -> Value {
    let mut headers = json!({"retry-after": "30", "retry-after-ms": "30000"});
    if no_more_retry {
        headers["x-retry-metadata"] = json!("NO_MORE_RETRY");
    }
    json!({
        "type": "error",
        "error": {
            "type": "service_unavailable_error",
            "code": "server_is_overloaded",
            "message": "Our servers are currently overloaded. Please try again later.",
            "headers": headers
        }
    })
}

#[tokio::test]
async fn upstream_no_more_retry_blocks_same_account_recovery_for_a_short_retry_after() {
    for (name, websocket, status, body, content_type, blocked, policy, kind) in [
        (
            "sse-capacity",
            false,
            200,
            format!("event: error\ndata: {}\n\n", overload_event(true)),
            "text/event-stream",
            true,
            TransientRetryPolicy::RetryThenRotateAccount,
            ProviderErrorKind::UpstreamCapacityUnavailable,
        ),
        (
            "sse-capacity-without-signal",
            false,
            200,
            format!("event: error\ndata: {}\n\n", overload_event(false)),
            "text/event-stream",
            false,
            TransientRetryPolicy::RetryThenRotateAccount,
            ProviderErrorKind::UpstreamCapacityUnavailable,
        ),
        (
            "http-server-error",
            false,
            503,
            json!({"error":{"code":"server_error","type":"server_error","message":"retry later","headers":{"x-retry-metadata":"NO_MORE_RETRY","retry-after":"30"}}}).to_string(),
            "application/json",
            true,
            TransientRetryPolicy::RetryThenReturnError,
            ProviderErrorKind::Unavailable,
        ),
        (
            "websocket-capacity",
            true,
            503,
            json!({"error":{"code":"server_is_overloaded","type":"server_error","message":"Selected model is at capacity. Please try a different model.","headers":{"x-retry-metadata":"NO_MORE_RETRY","retry-after":"30"}}}).to_string(),
            "application/json",
            true,
            TransientRetryPolicy::RetryThenRotateAccount,
            ProviderErrorKind::UpstreamCapacityUnavailable,
        ),
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_provider_contract").await;
        let server = MockServer::start().await;
        let mut response = ResponseTemplate::new(status).insert_header("content-type", content_type);
        if status != 200 {
            response = response.insert_header("retry-after", "30");
        }
        Mock::given(method(if websocket { "GET" } else { "POST" }))
            .and(path("/codex/responses"))
            .respond_with(response.set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;
        let operation = if websocket {
            capacity_websocket_operation()
        } else {
            http_generate_operation()
        };
        let mut stream = provider_with_base_url(&store, server.uri())
            .execute(
                planned_request("openai", operation),
                context("req_no_more_retry", CancellationToken::new()),
            )
            .await
            .unwrap();
        let (_, error) = stream_failure(&mut stream).await;
        assert_eq!(error.kind(), kind, "{name}");
        assert_eq!(error.same_account_retry_blocked(), blocked, "{name}");
        assert!(!error.retry_is_prohibited(), "{name}");
        assert_eq!(error.retry_after(), Some(Duration::from_secs(30)), "{name}");
        assert!(
            matches!(
                error.pre_delivery_retry(),
                Some(PreDeliveryRetry::SameAccountTransientRetry {
                    policy: actual,
                    ..
                }) if actual == policy
            ),
            "{name} preserved the exhaustion policy: {:?}",
            error.pre_delivery_retry()
        );
        server.verify().await;
    }
}

#[tokio::test]
async fn capacity_retry_local_backoff_config_marks_overload_without_losing_retry_after_or_no_more_retry()
 {
    let settings = provider_openai::CodexCapacityRetrySettings {
        fallback_to_local_backoff: true,
        initial_delay_seconds: 3,
        max_delay_seconds: 12,
    };
    for (name, websocket, status, body, content_type, blocked, expect_fallback) in [
        (
            "sse-capacity",
            false,
            200,
            format!(
                "event: error\ndata: {}\n\n",
                json!({
                    "type": "error",
                    "error": {
                        "type": "service_unavailable_error",
                        "code": "server_is_overloaded",
                        "message": "Our servers are currently overloaded. Please try again later.",
                        "headers": {"retry-after": "358", "retry-after-ms": "358000"}
                    }
                })
            ),
            "text/event-stream",
            false,
            true,
        ),
        (
            "sse-capacity-no-more-retry",
            false,
            200,
            format!(
                "event: error\ndata: {}\n\n",
                json!({
                    "type": "error",
                    "error": {
                        "type": "service_unavailable_error",
                        "code": "server_is_overloaded",
                        "message": "Our servers are currently overloaded. Please try again later.",
                        "headers": {"retry-after": "358", "x-retry-metadata": "NO_MORE_RETRY"}
                    }
                })
            ),
            "text/event-stream",
            true,
            true,
        ),
        (
            "http-503-capacity",
            false,
            503,
            json!({
                "error": {
                    "type": "service_unavailable_error",
                    "code": "server_is_overloaded",
                    "message": "Our servers are currently overloaded. Please try again later."
                }
            })
            .to_string(),
            "application/json",
            false,
            true,
        ),
        (
            "websocket-capacity",
            true,
            503,
            json!({
                "error": {
                    "type": "server_error",
                    "code": "server_is_overloaded",
                    "message": "Selected model is at capacity. Please try a different model."
                }
            })
            .to_string(),
            "application/json",
            false,
            true,
        ),
        (
            "http-503-server-error-not-capacity",
            false,
            503,
            json!({
                "error": {
                    "type": "server_error",
                    "code": "server_error",
                    "message": "retry later"
                }
            })
            .to_string(),
            "application/json",
            false,
            false,
        ),
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_provider_contract").await;
        let server = MockServer::start().await;
        let mut response =
            ResponseTemplate::new(status).insert_header("content-type", content_type);
        if status != 200 {
            response = response.insert_header("retry-after", "358");
        }
        Mock::given(method(if websocket { "GET" } else { "POST" }))
            .and(path("/codex/responses"))
            .respond_with(response.set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;
        let operation = if websocket {
            capacity_websocket_operation()
        } else {
            http_generate_operation()
        };
        let provider = Arc::new(
            Arc::try_unwrap(provider_with_base_url(&store, server.uri()))
                .unwrap_or_else(|_| panic!("unique test provider"))
                .with_capacity_retry(settings),
        );
        let mut stream = provider
            .execute(
                planned_request("openai", operation),
                context("req_capacity_local_backoff", CancellationToken::new()),
            )
            .await
            .unwrap();
        let (_, error) = stream_failure(&mut stream).await;
        assert_eq!(error.same_account_retry_blocked(), blocked, "{name}");
        assert_eq!(
            error.retry_after(),
            Some(Duration::from_secs(358)),
            "{name}"
        );
        if expect_fallback {
            assert_eq!(
                error.kind(),
                ProviderErrorKind::UpstreamCapacityUnavailable,
                "{name}"
            );
            assert!(
                matches!(
                    error.pre_delivery_retry(),
                    Some(PreDeliveryRetry::SameAccountTransientRetry {
                        initial_delay,
                        max_delay,
                        jitter,
                        fallback_to_local_backoff_on_retry_after_exceeded: true,
                        policy: TransientRetryPolicy::RetryThenRotateAccount,
                    }) if initial_delay == Duration::from_secs(3)
                        && max_delay == Duration::from_secs(12)
                        && jitter >= Duration::from_millis(100)
                        && jitter < Duration::from_millis(1000)
                ),
                "{name}: {:?}",
                error.pre_delivery_retry()
            );
        } else {
            assert_eq!(error.kind(), ProviderErrorKind::Unavailable, "{name}");
            assert!(
                matches!(
                    error.pre_delivery_retry(),
                    Some(PreDeliveryRetry::SameAccountTransientRetry {
                        fallback_to_local_backoff_on_retry_after_exceeded: false,
                        policy: TransientRetryPolicy::RetryThenReturnError,
                        ..
                    })
                ),
                "{name}: {:?}",
                error.pre_delivery_retry()
            );
        }
        server.verify().await;
    }

    // 同时覆盖 WebSocket 已建连后的流内 server_is_overloaded 错误帧
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = accept_codex_test_websocket(socket).await;
        socket.next().await.unwrap().unwrap();
        socket
            .send(Message::Text(
                json!({
                    "type": "error",
                    "error": {
                        "type": "service_unavailable_error",
                        "code": "server_is_overloaded",
                        "message": "Our servers are currently overloaded. Please try again later.",
                        "headers": {"retry-after": "358", "retry-after-ms": "358000"}
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
    });
    let provider = Arc::new(
        Arc::try_unwrap(provider_with_base_url(&store, base))
            .unwrap_or_else(|_| panic!("unique test provider"))
            .with_capacity_retry(settings),
    );
    let mut stream = provider
        .execute(
            planned_request("openai", capacity_websocket_operation()),
            context(
                "req_ws_stream_capacity_local_backoff",
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
    let (_, error) = stream_failure(&mut stream).await;
    assert_eq!(error.kind(), ProviderErrorKind::UpstreamCapacityUnavailable);
    assert!(!error.same_account_retry_blocked());
    assert_eq!(error.retry_after(), Some(Duration::from_secs(358)));
    assert!(matches!(
        error.pre_delivery_retry(),
        Some(PreDeliveryRetry::SameAccountTransientRetry {
            initial_delay,
            max_delay,
            jitter,
            fallback_to_local_backoff_on_retry_after_exceeded: true,
            policy: TransientRetryPolicy::RetryThenRotateAccount,
        }) if initial_delay == Duration::from_secs(3)
            && max_delay == Duration::from_secs(12)
            && jitter >= Duration::from_millis(100)
            && jitter < Duration::from_millis(1000)
    ));
    server.await.unwrap();
}
