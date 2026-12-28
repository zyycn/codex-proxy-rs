//! 验证 OpenAI HTTP 客户端的 CA、错误响应、SSE 与超时处理

use super::*;

#[tokio::test]
async fn inline_audio_should_reach_codex_and_preserve_streamed_text_and_reported_usage() {
    let server = wiremock::MockServer::start().await;
    let model = "gpt-6.3-astra";
    let wav = "UklGRjQAAABXQVZFZm10IBAAAAABAAEAQB8AAIA+AAACABAAZGF0YRAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let input = json!({"role":"user", "content":[
        {"type":"input_audio","audio_url":format!("data:audio/wav;base64,{wav}")},
        {"type":"input_text","text":"Describe the sound"}
    ]});
    let delta = json!({"type":"response.output_text.delta","delta":"silence"});
    let completed = json!({"type":"response.completed","response":{
        "id":"resp_audio","model":model,"status":"completed","output":[],
        "usage":{"input_tokens":24,"output_tokens":1,"total_tokens":25,
                 "input_tokens_details":{"audio_tokens":12}}
    }});
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/codex/responses"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(
            format!("data: {delta}\n\ndata: {completed}\n\n"),
            "text/event-stream",
        ))
        .expect(2)
        .mount(&server)
        .await;
    let client = CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        server.uri(),
        test_wire_profile(),
    );
    let chat = json!({"model":model, "stream":true,"messages":[{"role":"user","content":[
        {"type":"input_audio","input_audio":{"data":wav,"format":"wav"}},
        {"type":"text","text":"Describe the sound"}
    ]}]});
    let converted =
        gateway_protocol::chat_completions::responses::convert_request(chat.as_object().unwrap())
            .expect("convert Chat audio");
    for body in [
        codex_request_body(model, "", vec![input.clone()]),
        converted,
    ] {
        let mut request = encode_request_with_headers(body, &[]);
        request.force_http_sse = true;
        let response = client
            .create_response(&request, request_context("req_audio", None))
            .await
            .unwrap();
        assert!(response.body.contains(&delta.to_string()));
        assert_eq!(response.usage.expect("reported usage").input_tokens, 24);
    }
    for request in server.received_requests().await.unwrap() {
        let bytes = zstd::stream::decode_all(request.body.as_slice()).expect("Codex zstd body");
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["model"], model);
        assert_eq!(body["input"][0]["role"], "user");
        assert_eq!(body["input"][0]["content"], input["content"]);
    }
}

#[test]
fn custom_ca_should_report_environment_cache_key_consistently() {
    const CASE_ENV: &str = "CODEX_PROXY_TEST_CUSTOM_CA_CACHE_KEY_CASE";
    const CASE_COMPLETED: &str = "custom-ca-cache-key-case-completed:";
    const SSL_CERT_PATH: &str = "/tmp/codex-proxy-ssl-cert-file.pem";
    const CODEX_CA_PATH: &str = "/tmp/codex-proxy-codex-ca-certificate.pem";

    if let Ok(case) = std::env::var(CASE_ENV) {
        let expected = match case.as_str() {
            "unset" => None,
            "ssl_cert_file" => Some(format!(
                "{}={SSL_CERT_PATH}",
                provider_openai::transport::tls::SSL_CERT_FILE_ENV
            )),
            "codex_ca_priority" => Some(format!(
                "{}={CODEX_CA_PATH}",
                provider_openai::transport::tls::CODEX_CA_CERT_ENV
            )),
            _ => panic!("unknown custom CA cache key test case: {case}"),
        };

        assert_eq!(
            provider_openai::transport::tls::custom_ca_env_cache_key(),
            expected
        );
        println!("\n{CASE_COMPLETED}{case}");
        return;
    }

    let current_exe = std::env::current_exe().expect("current test binary path");
    let cases = [
        ("unset", None, None),
        (
            "ssl_cert_file",
            None,
            Some((
                provider_openai::transport::tls::SSL_CERT_FILE_ENV,
                SSL_CERT_PATH,
            )),
        ),
        (
            "codex_ca_priority",
            Some((
                provider_openai::transport::tls::CODEX_CA_CERT_ENV,
                CODEX_CA_PATH,
            )),
            Some((
                provider_openai::transport::tls::SSL_CERT_FILE_ENV,
                SSL_CERT_PATH,
            )),
        ),
    ];

    for (case, codex_ca, ssl_cert_file) in cases {
        let mut command = Command::new(&current_exe);
        command
            .arg("--exact")
            .arg("transport::http_client::custom_ca_should_report_environment_cache_key_consistently")
            .arg("--nocapture")
            .env(CASE_ENV, case)
            .env_remove(provider_openai::transport::tls::CODEX_CA_CERT_ENV)
            .env_remove(provider_openai::transport::tls::SSL_CERT_FILE_ENV);
        if let Some((key, value)) = codex_ca {
            command.env(key, value);
        }
        if let Some((key, value)) = ssl_cert_file {
            command.env(key, value);
        }

        let output = command.output().expect("run isolated custom CA case");
        assert!(
            output.status.success(),
            "isolated custom CA case {case} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // libtest 匹配零个测试也返回成功；完成标记证明该环境分支执行了生产断言
        let stdout = String::from_utf8_lossy(&output.stdout);
        let completed = format!("{CASE_COMPLETED}{case}");
        assert_eq!(
            stdout.lines().filter(|line| *line == completed).count(),
            1,
            "isolated custom CA case {case} did not complete exactly once\nstdout:\n{stdout}"
        );
    }
}

#[tokio::test]
async fn codex_backend_client_should_preserve_oversized_compressed_error_response() {
    let server = wiremock::MockServer::start().await;
    let large_error_body = "x".repeat(1024 * 1024 + 17);
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/codex/responses"))
        .respond_with(
            wiremock::ResponseTemplate::new(500)
                .append_header("x-future-error", "first")
                .append_header("x-future-error", "second")
                .insert_header("x-request-id", "req-upstream-error")
                .insert_header("set-cookie", "account-secret=value")
                .insert_header("authorization", "Bearer response-secret")
                .insert_header("connection", "x-hop-secret")
                .insert_header("x-hop-secret", "hop-secret")
                .insert_header("content-encoding", "zstd")
                .set_body_raw(
                    zstd::stream::encode_all(large_error_body.as_bytes(), 1).unwrap(),
                    "application/problem+json; charset=utf-8",
                ),
        )
        .mount(&server)
        .await;
    let client = CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        server.uri(),
        test_wire_profile(),
    );
    let mut request = codex_request("gpt-5.5", "", Vec::new());
    request.force_http_sse = true;

    let result = client
        .create_response(
            &request,
            CodexRequestContext {
                response_control: None,
                trace: None,
                authorization: "Bearer access-token",
                account_id: Some("chatgpt-account"),
                request_id: "req_large_error",
                turn_state: None,
                turn_metadata: None,
                version: None,
                codex_window_id: None,
                parent_thread_id: None,
                cookie_header: None,
                installation_id: None,
                correlation_scope: None,
                session_id: None,
                thread_id: None,
                client_request_id: None,
                account_selection: Default::default(),
            },
        )
        .await;

    let Err(CodexClientError::Upstream {
        status,
        body,
        client_response: Some(client_response),
        diagnostics,
        ..
    }) = result
    else {
        panic!("expected upstream error");
    };
    assert_eq!(status, reqwest::StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        diagnostics.response_origin.unwrap().as_str(),
        format!("{}/codex/responses", server.uri())
    );
    assert_eq!(body, large_error_body);
    assert_eq!(client_response.status(), 500);
    assert_eq!(
        client_response.content_type(),
        Some(b"application/problem+json; charset=utf-8".as_slice())
    );
    let future_values = client_response
        .client_headers()
        .iter()
        .filter(|(name, _)| name == "x-future-error")
        .map(|(_, value)| value.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(
        future_values,
        vec![b"first".as_slice(), b"second".as_slice()]
    );
    assert!(
        client_response
            .client_headers()
            .iter()
            .any(|(name, value)| {
                name == "x-request-id" && value.as_ref() == b"req-upstream-error"
            })
    );
    for excluded in [
        "content-type",
        "content-length",
        "content-encoding",
        "set-cookie",
        "authorization",
        "connection",
        "x-hop-secret",
    ] {
        assert!(
            client_response
                .client_headers()
                .iter()
                .all(|(name, _)| name != excluded),
            "unexpected forwarded header {excluded}"
        );
    }
    assert_eq!(client_response.body().as_ref(), large_error_body.as_bytes());
}

#[tokio::test]
async fn codex_backend_client_should_parse_retry_after_from_rate_limit_error_body() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/codex/responses"))
        .respond_with(wiremock::ResponseTemplate::new(429).set_body_json(json!({
            "error": {
                "code": "rate_limit_exceeded",
                "message": "Rate limit exceeded, try again in 12s"
            }
        })))
        .mount(&server)
        .await;
    let client = CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        server.uri(),
        test_wire_profile(),
    );
    let mut request = codex_request("gpt-5.5", "", Vec::new());
    request.force_http_sse = true;

    let result = client
        .create_response(
            &request,
            CodexRequestContext {
                response_control: None,
                trace: None,
                authorization: "Bearer access-token",
                account_id: Some("chatgpt-account"),
                request_id: "req_http_retry_after_body",
                turn_state: None,
                turn_metadata: None,
                version: None,
                codex_window_id: None,
                parent_thread_id: None,
                cookie_header: None,
                installation_id: None,
                correlation_scope: None,
                session_id: None,
                thread_id: None,
                client_request_id: None,
                account_selection: Default::default(),
            },
        )
        .await;

    let Err(CodexClientError::Upstream {
        status,
        retry_after_seconds,
        ..
    }) = result
    else {
        panic!("expected upstream error");
    };
    assert_eq!(status, reqwest::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(retry_after_seconds, Some(12));
}

#[tokio::test]
async fn codex_backend_http_sse_should_capture_structured_rate_limit_event_updates() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/codex/responses"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(concat!(
                    "event: codex.rate_limits\n",
                    "data: {\"type\":\"codex.rate_limits\",\"rate_limits\":{\"allowed\":true,\"limit_reached\":false,\"primary\":{\"used_percent\":100,\"window_minutes\":300,\"reset_at\":1893456300}}}\n\n",
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_http_rate_limits\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n"
                )),
        )
        .mount(&server)
        .await;
    let client = CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        server.uri(),
        test_wire_profile(),
    );
    let mut request = codex_request("gpt-5.5", "", Vec::new());
    request.force_http_sse = true;

    let trace = gateway_core::diagnostics::TraceContext::new("req_http_rate_limit_event");
    let response = client
        .create_response(
            &request,
            request_context("req_http_rate_limit_event", Some("acct")).with_trace(&trace),
        )
        .await
        .expect("HTTP SSE response");
    let structured = response
        .rate_limit_headers
        .iter()
        .filter(|(name, _)| matches!(name.as_str(), "x-codex-allowed" | "x-codex-limit-reached"))
        .cloned()
        .collect::<Vec<_>>();

    assert_eq!(
        structured,
        vec![
            ("x-codex-allowed".to_owned(), "true".to_owned()),
            ("x-codex-limit-reached".to_owned(), "false".to_owned()),
        ]
    );
    let snapshot = trace.snapshot().unwrap();
    let events = snapshot["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|event| event["data"]["eventType"] == "codex.rate_limits")
    );
    assert!(
        events
            .iter()
            .any(|event| event["data"]["eventType"] == "response.completed")
    );
}

#[tokio::test]
async fn codex_backend_http_sse_setup_timeout_bounds_a_blocked_upload() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = CodexBackendClient::new(
        reqwest::Client::builder()
            .no_proxy()
            .http2_prior_knowledge()
            .build()
            .unwrap(),
        format!("http://{}", listener.local_addr().unwrap()),
        test_wire_profile(),
    );
    // 压缩后也要超过 HTTP/2 初始窗口，上游不归还窗口，上传无法完成
    let mut input = vec![0; 96 * 1024];
    getrandom::fill(&mut input).unwrap();
    let mut request = codex_request("gpt-5.5", STANDARD.encode(input), Vec::new());
    request.force_http_sse = true;
    let opening =
        client.create_response_stream(&request, request_context("req_upload", Some("acct")));
    tokio::pin!(opening);
    let upstream = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut connection = h2::server::handshake(socket).await.unwrap();
        let (request, reply) = connection.accept().await.unwrap().unwrap();
        let length = request.headers()["content-length"]
            .to_str()
            .unwrap()
            .parse::<usize>()
            .unwrap();
        assert!(length > 65_535);
        let mut body = request.into_body();
        tokio::select! {
            _ = connection.accept() => panic!("unexpected HTTP/2 connection change"),
            chunk = body.data() => assert!(!chunk.unwrap().unwrap().is_empty()),
        }
        assert!(!body.is_end_stream());
        (connection, body, reply)
    };
    let _stalled = tokio::select! {
        result = timeout(Duration::from_secs(5), upstream) => result.unwrap(),
        _ = &mut opening => panic!("request failed before upload"),
    };
    tokio::time::pause();
    assert!(
        timeout(Duration::from_secs(299), &mut opening)
            .await
            .is_err()
    );
    let result = timeout(Duration::from_secs(2), opening).await.unwrap();
    assert!(matches!(result, Err(CodexClientError::StreamSetupTimeout {
        timeout, headers: None, ..
    }) if timeout == Duration::from_secs(300)));
}

#[tokio::test]
async fn codex_backend_http_sse_idle_timeout_resets_after_headers_and_each_chunk() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_http_request_with_body(&mut stream).await;
        // 真实连接就绪后才推进时间，避免虚拟时钟抢在套接字前触发超时
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(240)).await;
        tokio::time::resume();
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        stream
    };
    let client = CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        base_url,
        test_wire_profile(),
    );
    let mut request = codex_request("gpt-5.5", "", Vec::new());
    request.force_http_sse = true;

    let (response, mut socket) = tokio::join!(
        client.create_response_stream(&request, request_context("req_http_idle", Some("acct"))),
        server
    );
    let mut response = response.unwrap();
    let mut first = response.body.next();
    tokio::time::pause();
    assert!(timeout(Duration::from_secs(240), &mut first).await.is_err());
    tokio::time::resume();
    socket.write_all(b"data: {}\n\n").await.unwrap();
    first.await.unwrap().unwrap();

    tokio::time::pause();
    let mut next = response.body.next();
    assert!(timeout(Duration::from_secs(299), &mut next).await.is_err());
    let Some(Err(CodexClientError::StreamIdleTimeout { timeout })) =
        timeout(Duration::from_secs(2), next).await.unwrap()
    else {
        panic!("expected HTTP/SSE idle timeout");
    };
    assert_eq!(timeout, Duration::from_secs(5 * 60));
}

#[tokio::test]
async fn codex_backend_client_should_capture_forwardable_response_metadata() {
    let server = wiremock::MockServer::start().await;
    let body = concat!(
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n"
    );
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/codex/responses"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .insert_header("x-request-id", "upstream-request")
                .insert_header("openai-model", "gpt-5.5-2026-07-01")
                .insert_header("x-models-etag", "models-v2")
                .insert_header("x-reasoning-included", "true")
                .insert_header("x-codex-turn-state", "turn-state-from-upstream")
                .insert_header("openai-processing-ms", "42")
                .append_header("x-future-multi", "first")
                .append_header("x-future-multi", "second")
                .insert_header(
                    "x-future-bytes",
                    reqwest::header::HeaderValue::from_bytes(b"\xffopaque")
                        .expect("non-UTF-8 header value"),
                )
                .insert_header("set-cookie", "secret=value")
                .insert_header("authorization", "Bearer response-secret")
                .insert_header("chatgpt-account-id", "account-secret")
                .insert_header("connection", "x-hop-secret")
                .insert_header("x-hop-secret", "hop-secret")
                .insert_header("x-codex-primary-used-percent", "15")
                .insert_header("x-codex-code-review-primary-used-percent", "20")
                .insert_header("x-codex-promo-message", "internal quota notice")
                .insert_header("x-codex-safety-buffering-enabled", "true")
                .insert_header("retry-after", "17")
                .insert_header("x-ratelimit-remaining", "23")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    let client = CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        server.uri(),
        test_wire_profile(),
    );
    let mut request = codex_request("gpt-5.5", "", Vec::new());
    request.force_http_sse = true;

    let response = client
        .create_response(
            &request,
            CodexRequestContext {
                response_control: None,
                trace: None,
                authorization: "Bearer access-token",
                account_id: Some("chatgpt-account"),
                request_id: "req_response_metadata",
                turn_state: None,
                turn_metadata: None,
                version: None,
                codex_window_id: None,
                parent_thread_id: None,
                cookie_header: None,
                installation_id: None,
                correlation_scope: None,
                session_id: None,
                thread_id: None,
                client_request_id: None,
                account_selection: Default::default(),
            },
        )
        .await
        .expect("response should succeed");

    assert_eq!(
        response.response_metadata.models_etag.as_deref(),
        Some("models-v2")
    );
    assert!(response.response_metadata.reasoning_included);
    let mut names = response
        .response_metadata
        .client_headers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    names.sort_unstable();
    assert_eq!(
        names,
        vec![
            "date",
            "openai-model",
            "openai-processing-ms",
            "retry-after",
            "x-codex-safety-buffering-enabled",
            "x-codex-turn-state",
            "x-future-bytes",
            "x-future-multi",
            "x-future-multi",
            "x-models-etag",
            "x-ratelimit-remaining",
            "x-reasoning-included",
            "x-request-id"
        ]
    );
    assert_eq!(
        response
            .response_metadata
            .client_headers
            .iter()
            .filter(|(name, _)| name == "x-future-multi")
            .map(|(_, value)| value.as_ref())
            .collect::<Vec<_>>(),
        vec![b"first".as_slice(), b"second".as_slice()]
    );
    assert!(
        response
            .response_metadata
            .client_headers
            .iter()
            .any(|(name, value)| { name == "x-future-bytes" && value.as_ref() == b"\xffopaque" })
    );
    assert!(
        response
            .response_metadata
            .client_headers
            .iter()
            .any(|(name, value)| {
                name == "x-codex-turn-state" && value.as_ref() == b"turn-state-from-upstream"
            })
    );
    for blocked in [
        "set-cookie",
        "authorization",
        "chatgpt-account-id",
        "connection",
        "x-hop-secret",
        "content-type",
        "content-length",
    ] {
        assert!(
            !names.contains(&blocked),
            "leaked response header {blocked}"
        );
    }
    assert_eq!(response.set_cookie_headers, vec!["secret=value"]);
    for expected in [
        ("x-codex-primary-used-percent", "15"),
        ("x-codex-code-review-primary-used-percent", "20"),
        ("x-codex-promo-message", "internal quota notice"),
        ("retry-after", "17"),
        ("x-ratelimit-remaining", "23"),
    ] {
        assert!(
            response
                .rate_limit_headers
                .iter()
                .any(|(name, value)| name == expected.0 && value == expected.1),
            "missing locally observed rate-limit header {}",
            expected.0
        );
    }
}

#[tokio::test]
async fn build_reqwest_client_should_reuse_cached_connection_pool() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut first_stream, _) = listener.accept().await.unwrap();
        read_http_request(&mut first_stream).await;
        write_empty_http_response(&mut first_stream).await;

        tokio::select! {
            request = read_http_request(&mut first_stream) => {
                write_empty_http_response(&mut first_stream).await;
                !request.is_empty()
            }
            accepted = listener.accept() => {
                let (mut second_stream, _) = accepted.unwrap();
                read_http_request(&mut second_stream).await;
                write_empty_http_response(&mut second_stream).await;
                false
            }
            () = tokio::time::sleep(Duration::from_millis(500)) => false,
        }
    });

    let url = format!("http://{addr}/reuse");
    // 前后分别取得生产缓存中的客户端，避免只验证单个 reqwest client 自身能复用连接
    // 本地服务使用 HTTP/1.1；该断言不代表已验证 HTTP/2 的 idle ping 或保活间隔
    let client = provider_openai::transport::build_reqwest_client().unwrap();
    client.get(&url).send().await.unwrap().text().await.unwrap();
    let client = provider_openai::transport::build_reqwest_client().unwrap();
    client.get(&url).send().await.unwrap().text().await.unwrap();

    assert!(server.await.unwrap());
}
