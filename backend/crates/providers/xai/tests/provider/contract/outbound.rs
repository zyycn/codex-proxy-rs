//! 验证 xAI 最终出站改写与真实传输、取消及账号事实的边界

use super::*;
use gateway_core::engine::middleware::outbound;
use provider_xai::ReqwestGrokInferenceTransport;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[derive(Debug)]
struct Rewrite {
    uri: String,
    calls: Arc<AtomicUsize>,
    invalid_header: bool,
}

impl MiddlewarePlan for Rewrite {
    fn has_outbound(&self, _context: &MiddlewareContext) -> bool {
        true
    }

    fn handle(
        &self,
        _: MiddlewareContext,
        request: MiddlewareRequest,
        next: MiddlewareNext,
    ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
        next.run(request)
    }

    fn handle_outbound(
        &self,
        context: MiddlewareContext,
        mut request: outbound::Request,
        next: outbound::Next,
    ) -> BoxFuture<'static, Result<outbound::Request, MiddlewareError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(context.mount(), MiddlewareMount::Outbound);
        assert!(
            request
                .headers
                .iter()
                .any(|header| header.name() == "user-agent")
        );
        assert!(serde_json::from_slice::<Value>(&request.body).is_ok());
        request.target = outbound::Target::Http {
            method: reqwest::Method::PATCH,
            uri: self.uri.parse().unwrap(),
        };
        request.headers = vec![
            MiddlewareHeader::new("x-multi", Bytes::from_static(b"one")),
            MiddlewareHeader::new("X-Multi", Bytes::from_static(b"two")),
            MiddlewareHeader::new("x-raw", Bytes::from_static(b"\x80")),
            MiddlewareHeader::new("Forwarded", Bytes::from_static(b"for=192.0.2.2")),
        ];
        if self.invalid_header {
            request
                .headers
                .push(MiddlewareHeader::new("invalid\nheader", Bytes::new()));
        }
        request.body = Bytes::from_static(b"\0\xffoutbound\x80");
        next.run(request)
    }
}

#[tokio::test]
async fn outbound_sends_final_method_headers_and_binary_bytes_for_generation() {
    {
        let server = MockServer::start().await;
        let response = SUCCESS_SSE.to_vec();
        Mock::given(method("PATCH"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(response, "text/event-stream"))
            .expect(1)
            .mount(&server)
            .await;
        let origin = url::Url::parse(&server.uri()).unwrap();
        let transport = Arc::new(
            ReqwestGrokInferenceTransport::new(crate::support::loopback_endpoint_policy(&origin))
                .unwrap(),
        );
        let provider = provider_with_catalog_transport(
            StubSelector::success(),
            transport,
            StubRecovery::new(GrokCredentialRecoveryOutcome::Unavailable),
            Arc::new(StaticCatalogTransport),
        )
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let operation = operation();
        let events = provider
            .execute(
                provider_request_with_operation("xai", operation),
                context_with_middleware(Arc::new(Rewrite {
                    uri: origin.join("v1/responses").unwrap().to_string(),
                    calls: Arc::clone(&calls),
                    invalid_header: false,
                })),
            )
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let sent = &requests[0];
        assert_eq!(sent.body, b"\0\xffoutbound\x80");
        assert!(!sent.headers.contains_key("user-agent"));
        assert!(!sent.headers.contains_key("authorization"));
        // 底层 reqwest 的缺省 Accept 不在可禁止范围内
        assert_eq!(sent.headers["accept"], "*/*");
        assert!(!sent.headers.contains_key("content-type"));
        assert_eq!(
            sent.headers
                .get_all("x-multi")
                .iter()
                .map(|value| value.as_bytes())
                .collect::<Vec<_>>(),
            vec![b"one", b"two"]
        );
        assert_eq!(sent.headers["x-raw"].as_bytes(), b"\x80");
        assert_eq!(sent.headers["forwarded"], "for=192.0.2.2");
    }
}

#[tokio::test]
async fn invalid_outbound_header_fails_before_send_without_repair_or_retry() {
    let transport = StubInferenceTransport::success();
    let provider = provider(StubSelector::success(), transport.clone()).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let mut stream = Arc::clone(&provider)
        .execute(
            provider_request("xai"),
            context_with_middleware(Arc::new(Rewrite {
                uri: "https://cli-chat-proxy.grok.com/v1/responses".to_owned(),
                calls: Arc::clone(&calls),
                invalid_header: true,
            })),
        )
        .await
        .unwrap();
    let error = stream.next().await.unwrap().unwrap_err();
    assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert!(error.retry_is_prohibited());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
    drop(stream);
    execute_successfully(&provider, operation()).await;
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unpolled_stream_does_not_run_outbound_or_send() {
    let transport = StubInferenceTransport::success();
    let provider = provider(StubSelector::success(), transport.clone()).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let stream = Arc::clone(&provider)
        .execute(
            provider_request("xai"),
            context_with_middleware(Arc::new(Rewrite {
                uri: "https://cli-chat-proxy.grok.com/v1/responses".to_owned(),
                calls: Arc::clone(&calls),
                invalid_header: false,
            })),
        )
        .await
        .unwrap();
    drop(stream);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
    execute_successfully(&provider, operation()).await;
}

#[tokio::test]
async fn outbound_target_outside_transport_policy_fails_without_sending_or_retry() {
    let server = MockServer::start().await;
    let origin = url::Url::parse(&server.uri()).unwrap();
    let provider = provider_with_catalog_transport(
        StubSelector::success(),
        Arc::new(
            ReqwestGrokInferenceTransport::new(crate::support::loopback_endpoint_policy(&origin))
                .unwrap(),
        ),
        StubRecovery::new(GrokCredentialRecoveryOutcome::Unavailable),
        Arc::new(StaticCatalogTransport),
    )
    .await;
    let stream = provider
        .execute(
            provider_request("xai"),
            context_with_middleware(Arc::new(Rewrite {
                uri: origin.join("unsupported-target").unwrap().to_string(),
                calls: Arc::new(AtomicUsize::new(0)),
                invalid_header: false,
            })),
        )
        .await
        .unwrap();
    let error = stream
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .find_map(Result::err)
        .expect("transport policy rejection");
    assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert!(error.retry_is_prohibited());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[derive(Debug)]
struct RedirectToFixture(String);

impl MiddlewarePlan for RedirectToFixture {
    fn has_outbound(&self, _: &MiddlewareContext) -> bool {
        true
    }

    fn handle(
        &self,
        _: MiddlewareContext,
        request: MiddlewareRequest,
        next: MiddlewareNext,
    ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
        next.run(request)
    }

    fn handle_outbound(
        &self,
        _: MiddlewareContext,
        mut request: outbound::Request,
        next: outbound::Next,
    ) -> BoxFuture<'static, Result<outbound::Request, MiddlewareError>> {
        request.target = outbound::Target::Http {
            method: reqwest::Method::POST,
            uri: self.0.parse().unwrap(),
        };
        next.run(request)
    }
}

#[tokio::test]
async fn native_and_chat_filter_downstream_environment_and_preserve_business_context() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let server = MockServer::start().await;
    let response = [
        json!({"type":"response.created","response":{"id":"resp_fixture","model":MODEL}}),
        json!({"type":"response.completed","response":{"id":"resp_fixture","model":MODEL,"status":"completed","output":[{"id":"msg_fixture","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"hello","annotations":[]}]}],"usage":{"input_tokens":2,"output_tokens":1,"total_tokens":3}}}),
    ].into_iter().map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())).collect::<String>();
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response, "text/event-stream"))
        .expect(2)
        .mount(&server)
        .await;
    let origin = url::Url::parse(&server.uri()).unwrap();
    let transport = Arc::new(
        ReqwestGrokInferenceTransport::new(crate::support::loopback_endpoint_policy(&origin))
            .unwrap(),
    );
    let provider = provider_with_catalog_transport(
        StubSelector::success(),
        transport,
        StubRecovery::new(GrokCredentialRecoveryOutcome::Unavailable),
        Arc::new(StaticCatalogTransport),
    )
    .await;
    let downstream_environment_headers = [
        ("Forwarded", "for=192.0.2.1;proto=https"),
        ("X-Forwarded-For", "192.0.2.1"),
        ("x-forwarded-future-field", "downstream-route"),
        ("X-Real-IP", "192.0.2.1"),
        ("True-Client-IP", "192.0.2.1"),
        ("CF-Connecting-IP", "192.0.2.1"),
        ("cf-ipcountry", "CA"),
        ("cf-future-field", "downstream-environment"),
        ("Via", "1.1 downstream-proxy"),
        ("CDN-Loop", "downstream-cdn"),
        ("Origin", "https://client.example.test"),
        ("Referer", "https://client.example.test/workspace"),
        ("Sec-CH-UA", "downstream-browser"),
        ("sec-ch-ua-platform", "macOS"),
        ("Sec-Fetch-Site", "same-origin"),
        ("X-Stainless-OS", "MacOS"),
        ("x-stainless-future-field", "downstream-sdk"),
    ];
    let mut input_headers: Vec<(&str, &[u8])> = vec![
        ("Authorization", b"Bearer downstream-key"),
        ("x-api-key", b"downstream-key"),
        ("X-Goog-Api-Key", b"downstream-key"),
        ("ChatGPT-Account-Id", b"downstream-account"),
        ("X-Codex-Installation-Id", b"downstream-installation"),
        ("X-OAI-IS", b"downstream-integrity"),
        ("cookie", b"downstream-cookie"),
        ("x-grok-user-id", b"downstream-user"),
        ("x-grok-client-version", b"0.0.0"),
        ("x-grok-agent-id", b"downstream-agent"),
        ("x-grok-session-id", b"client-session"),
        ("x-grok-conv-id", b"client-session"),
        ("x-grok-conv-group-id", b"client-group"),
        ("x-grok-model-override", b"other-model"),
        ("x-xai-token-auth", b"other-auth"),
        ("accept-encoding", b"gzip"),
        ("x-compactions-remaining", b"1"),
        ("x-compaction-at", b"100000"),
        ("x-grok-doom-loop-check", b"1024"),
        ("x-grok-turn-idx", b"7"),
        ("Accept-Language", b"zh-CN"),
        ("session_id", b"client-business-alias"),
        ("x-cf-business-field", b"keep"),
        ("sec-ch-business", b"keep"),
        ("x-stainlessbusiness", b"keep"),
        (
            "traceparent",
            b"00-0123456789abcdef0123456789abcdef-0123456789abcdef-01",
        ),
        ("x-business", b"first"),
        ("X-Business", b"\x80second"),
    ];
    input_headers.extend(
        downstream_environment_headers
            .iter()
            .map(|(name, value)| (*name, value.as_bytes())),
    );
    let opaque = input_headers
        .into_iter()
        .map(|(name, value)| json!([name, STANDARD.encode(value)]))
        .collect::<Vec<_>>();
    let environment = "Workspace Path: /Users/fixture/project\nOS: macOS\nShell: zsh";
    for (protocol, body) in [
        (
            "openai",
            json!({"model":MODEL,"input":environment,"instructions":"Keep workspace paths intact","store":false,
            "reasoning":{"effort":"high"}, "extension":{"token":"business-value"}}),
        ),
        (
            "chat_completions",
            json!({"model":MODEL,"messages":[{"role":"user","content":"hello"}]}),
        ),
    ] {
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(protocol, object(body))
                .unwrap()
                .with_context(object(json!({"opaque_request_headers":opaque}))),
        ));
        let events = Arc::clone(&provider)
            .execute(
                provider_request_with_reasoning_operation("xai", operation),
                context_with_middleware(Arc::new(RedirectToFixture(format!(
                    "{}/v1/responses",
                    server.uri()
                )))),
            )
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert!(events.iter().all(Result::is_ok), "{events:?}");
    }
    let sent = server.received_requests().await.unwrap();
    for request in &sent {
        let headers = &request.headers;
        assert_ne!(headers["authorization"], "Bearer downstream-key");
        assert_ne!(headers["x-grok-user-id"], "downstream-user");
        assert_ne!(headers["x-grok-agent-id"], "downstream-agent");
        assert_ne!(headers["x-grok-client-version"], "0.0.0");
        assert_eq!(headers["x-xai-token-auth"], "xai-grok-cli");
        assert_eq!(headers["x-grok-model-override"], MODEL);
        for name in [
            "cookie",
            "x-api-key",
            "x-goog-api-key",
            "chatgpt-account-id",
            "x-codex-installation-id",
            "x-oai-is",
            "accept-encoding",
        ] {
            assert!(!headers.contains_key(name), "leaked {name}");
        }
        for (name, _) in downstream_environment_headers {
            assert!(!headers.contains_key(name), "leaked {name}");
        }
        for (name, value) in [
            ("accept-language", "zh-CN"),
            ("session_id", "client-business-alias"),
            ("x-cf-business-field", "keep"),
            ("sec-ch-business", "keep"),
            ("x-stainlessbusiness", "keep"),
        ] {
            assert_eq!(headers[name], value, "lost {name}");
        }
        assert_eq!(headers["x-compactions-remaining"], "1");
        assert_eq!(headers["x-compaction-at"], "100000");
        assert_eq!(headers["x-grok-doom-loop-check"], "1024");
        assert_eq!(headers["x-grok-turn-idx"], "7");
        assert_eq!(
            headers["traceparent"],
            "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01"
        );
        assert_eq!(
            headers
                .get_all("x-business")
                .iter()
                .map(|v| v.as_bytes())
                .collect::<Vec<_>>(),
            vec![b"first".as_slice(), b"\x80second".as_slice()]
        );
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(
            body["prompt_cache_key"].as_str(),
            headers["x-grok-session-id"].to_str().ok()
        );
        assert_eq!(headers["x-grok-session-id"], headers["x-grok-conv-id"]);
        assert_ne!(headers["x-grok-session-id"], "client-session");
        assert_ne!(headers["x-grok-conv-group-id"], "client-group");
    }
    let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(body["input"], environment);
    assert_eq!(body["instructions"], "Keep workspace paths intact");
    assert_eq!(body["extension"]["token"], "business-value");
    assert_eq!(body["store"], false);
    assert_eq!(body["reasoning"]["effort"], "high");
    assert_eq!(
        sent[0].headers["x-grok-conv-group-id"],
        sent[1].headers["x-grok-conv-group-id"]
    );
}

#[tokio::test]
async fn account_switch_drops_incoming_and_middleware_tracing_without_losing_business_headers() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let transport = StubInferenceTransport::success();
    let provider = provider(StubSelector::success(), transport.clone()).await;
    let state = ProviderSessionState::new(
        "xai",
        object(json!({
            "account_id":account_id("previous").as_str(), "session_id":"previous-session"
        })),
    )
    .unwrap();
    let request = GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", object(json!({"model":MODEL,"input":"next"})))
            .unwrap()
            .with_context(object(json!({"opaque_request_headers":[
                ["traceparent",STANDARD.encode(b"old-trace")],
                ["baggage",STANDARD.encode(b"old-account")],
                ["x-compactions-remaining",STANDARD.encode(b"1")]
            ]}))),
    )
    .with_provider_session_state(state);
    let observed = Arc::default();
    let plan = FrozenMiddlewarePlan::new(
        Arc::new(RecordingMiddleware {
            observed: Arc::clone(&observed),
            replacement: None,
            request_headers: vec![MiddlewareHeader::new(
                "Sentry-Trace",
                Bytes::from_static(b"old-plugin-trace"),
            )],
        }),
        ExtensionSetReference::new(
            ExtensionSetId::new("trace-fixture".to_owned()).unwrap(),
            Arc::new(TestExtensionLease),
        ),
    );
    let context = AttemptContext::new(
        gateway_core::engine::RequestAttemptContext::new(
            ModelRequestId::new("req_trace_fixture").unwrap(),
            ClientApiKeyId::new("key_xai_contract").unwrap(),
        )
        .with_middleware(
            Some(plan),
            Arc::from([]),
            "/v1/responses".to_owned(),
            ClientTransport::HttpSse,
        ),
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(30),
        selection_policy(),
        AccountAttemptContext::new(BTreeSet::new(), None, None),
        None,
        CancellationToken::new(),
    );
    let events = provider
        .execute(
            provider_request_with_operation("xai", Operation::Generate(request)),
            context,
        )
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;
    assert!(events.iter().all(Result::is_ok), "{events:?}");
    assert_eq!(
        observed.lock().unwrap()[0].2,
        gateway_core::account::AccountRelation::Different
    );
    let requests = transport.requests.lock().unwrap();
    let headers = requests[0].headers();
    assert!(headers.iter().all(|header| !matches!(
        header.name().to_ascii_lowercase().as_str(),
        "traceparent" | "tracestate" | "sentry-trace" | "baggage"
    )));
    assert!(headers.iter().any(
        |header| header.name() == "x-compactions-remaining" && header.value().as_ref() == b"1"
    ));
}

#[tokio::test]
async fn client_key_isolates_grok_session_headers_and_conversation_groups() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let transport = StubInferenceTransport::sequence((0..3).map(|_| InferenceMode::Success));
    let provider = provider(StubSelector::success(), transport.clone()).await;
    for client in ["key_tenant_a", "key_tenant_a", "key_tenant_b"] {
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("openai", object(json!({"model":MODEL,"input":"hello"})))
                .unwrap()
                .with_context(object(json!({"opaque_request_headers":[
                    ["x-grok-session-id",STANDARD.encode(b"client-session")],
                    ["x-grok-conv-group-id",STANDARD.encode(b"client-group")]
                ]}))),
        ));
        let context = AttemptContext::new(
            gateway_core::engine::RequestAttemptContext::new(
                ModelRequestId::new("req_tenant_fixture").unwrap(),
                ClientApiKeyId::new(client).unwrap(),
            ),
            NonZeroU32::MIN,
            SystemTime::now() + Duration::from_secs(30),
            selection_policy(),
            AccountAttemptContext::new(BTreeSet::new(), None, None),
            None,
            CancellationToken::new(),
        );
        let events = Arc::clone(&provider)
            .execute(provider_request_with_operation("xai", operation), context)
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert!(events.iter().all(Result::is_ok));
    }
    let requests = transport.requests.lock().unwrap();
    for (name, original) in [
        ("x-grok-session-id", b"client-session".as_slice()),
        ("x-grok-conv-group-id", b"client-group".as_slice()),
    ] {
        let values = requests
            .iter()
            .map(|request| {
                request
                    .headers()
                    .iter()
                    .find(|header| header.name() == name)
                    .unwrap()
                    .value()
            })
            .collect::<Vec<_>>();
        assert_eq!(values[0], values[1]);
        assert_ne!(values[0], values[2]);
        assert_ne!(values[0].as_ref(), original);
    }
}
