//! OpenAI 执行合同测试入口，以及协议转换与发送前校验测试

mod account_eligibility;
mod account_isolation;
mod cache_preference;
mod capacity;
mod catalog_startup;
mod chat_tools;
mod cookies;
pub(super) use cookies::cookie_provider;
mod correlation;
mod error_details;
mod guardian_model;
mod image_model_access;
mod images;
mod messages;
mod model_account_eligibility;
mod outbound;
pub(super) use outbound::{AccountObservations, outbound_context};
mod passthrough;
mod precommit;
mod privacy;
mod quota_usage;
mod recovery;
mod response_interrupt;
mod search_history;
mod search_model_access;
mod selection_retry;
pub(super) use selection_retry::{TestExecutionStore, execution_request};
mod session_binding;
mod socket_relay;
mod timing;
mod transcription;
mod transport;
mod turn_state;
mod upstream_adapter;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, atomic::Ordering};
use std::time::{Duration, SystemTime};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use chrono::Utc;
use futures::{SinkExt, StreamExt, future::BoxFuture};
use gateway_core::account::{
    AccountFeedbackStats, AccountWeight, CredentialState, FastMode, OpaqueProviderData,
    ProviderAccountId, ProviderAccountStore as _, QuotaAccessChange, QuotaAccessState,
    QuotaEvidence, QuotaObservation, QuotaState,
};
use gateway_core::engine::continuation::{
    ContinuationBinding, NativeContinuationPin, PreviousResponseId,
};
use gateway_core::engine::execution::ClientTransport;
use gateway_core::engine::middleware::{
    FrozenMiddlewarePlan, MiddlewareContext, MiddlewareError, MiddlewareHeader, MiddlewareMount,
    MiddlewareNext, MiddlewarePlan, MiddlewareRequest, MiddlewareResponse,
};
use gateway_core::engine::probe::AccountProbeTarget;
use gateway_core::engine::provider::{Provider as _, ProviderRequest};
use gateway_core::engine::{
    AccountAttemptContext, AttemptContext, AttemptTransport, ClientReplayTrigger,
    ContinuationAttempt, ModelRequestId, ProviderAccountStateOwner, RequestAttemptContext,
};
use gateway_core::error::{
    ContinuationFailure, ContinuationRecoveryDisposition, PreDeliveryRetry, ProviderErrorKind,
};
use gateway_core::event::{GatewayEvent, WebSocketPoolKind};
use gateway_core::lifecycle::CancellationToken;
use gateway_core::metering::Usage;
use gateway_core::operation::{
    CapabilityRequirements, GenerateRequest, ImageRequest, ImageRequestKind, Operation,
    OperationKind, ProtocolPayload, ProviderSessionState, RawJsonPayload, StandaloneSearchRequest,
};
use gateway_core::policy::ClientApiKeyId;
use gateway_core::routing::extensions::{ExtensionSetId, ExtensionSetLease, ExtensionSetReference};
use gateway_core::routing::{
    ClientRoutingScope, ConfigRevision, FrozenAccountScope, ModelCapabilities, ModelServiceTier,
    ProviderKind, ProviderModel, PublicModelId, RoutingContext, RuntimeAccount,
    RuntimeAccountDirectory, RuntimeSnapshot, UpstreamModelId,
};
use gateway_core::settings::OpenAiRequestCountry;
use gateway_core::settings::SettingsValues;
use gateway_core::upstream::UpstreamSendState;
use provider_openai::config::DEFAULT_STREAM_MAX_RETRIES;
use provider_openai::credential::{
    CodexCookiePolicy, CodexCredentialCatalogService, CodexCredentialQuotaService,
    CodexCredentialSelector, ImportCodexOAuthCredential,
};
use provider_openai::profile::{CodexWireProfile, CodexWireProfileState};
use provider_openai::transport::CodexWebSocketPool;
use provider_openai::{CodexProvider, OFFICIAL_CODEX_BASE_URL};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
use tracing_subscriber::fmt::MakeWriter;
use wiremock::matchers::{body_bytes, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::support::{
    MemoryAccountStore, MemoryCooldownPort, MemorySessionAffinity, MemorySessionExclusions,
    TestLeaseCoordinator, account_policy, catalog_cache, profile, secret,
};
use crate::transport::accept_codex_test_websocket;

#[tokio::test]
async fn account_client_preparation_keeps_ca_read_cause_without_exposing_path() {
    const CHILD: &str = "CPR_TEST_CA_PREPARATION_FAILURE";
    if std::env::var_os(CHILD).is_none() {
        let directory = tempfile::tempdir().unwrap();
        // 环境变量只影响隔离子进程，不能改变并发 TLS 测试的配置
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(CHILD, "1")
            .env(
                provider_openai::transport::tls::CODEX_CA_CERT_ENV,
                directory.path().join("PRIVATE_MISSING_CA.pem"),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    store.set_egress(
        "acct_provider_contract",
        Some(gateway_core::account::OutboundProxy::parse("http://127.0.0.1:9").unwrap()),
        None,
    );
    let error = provider_with_base_url(&store, "http://127.0.0.1:9".to_owned())
        .execute(
            planned_request("openai", generate_operation()),
            fallback_transport_context("req_ca_prepare"),
        )
        .await
        .err()
        .expect("CA failure must occur before returning a stream");
    assert_eq!(error.kind(), ProviderErrorKind::Protocol);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    let snapshot = error.stable_snapshot();
    let diagnostic = snapshot.diagnostic().unwrap();
    assert_eq!(diagnostic.stage(), Some("prepare"));
    assert_eq!(diagnostic.code(), Some("io_not_found"));
    assert!(diagnostic.as_str().contains("CODEX_CA_CERTIFICATE"));
    assert!(diagnostic.as_str().contains("OS cause:"));
    assert!(!diagnostic.as_str().contains("PRIVATE_"));
    let gateway = gateway_core::error::GatewayError::from_provider(&snapshot);
    assert_eq!(gateway.safe_message(), "Upstream protocol handling failed.");
    assert_eq!(gateway.diagnostic(), Some(diagnostic));
}

#[tokio::test]
async fn invalid_request_profile_preserves_diagnostic_before_any_upstream_send() {
    let store = Arc::new(MemoryAccountStore::default());
    let provider = provider_with_base_url(&store, "http://127.0.0.1:1".to_owned());
    let configuration = OpaqueProviderData::new(
        json!({
            "mode": "custom", "userAgent": "PRIVATE_USER_AGENT\n",
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    let error = provider
        .resolve_request_profile(&configuration)
        .unwrap_err();
    assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    let snapshot = error.stable_snapshot();
    let diagnostic = snapshot.diagnostic().unwrap();
    assert_eq!(diagnostic.stage(), Some("prepare"));
    assert_eq!(
        diagnostic.code(),
        Some("request_profile_user_agent_invalid")
    );
    assert!(!diagnostic.as_str().contains("PRIVATE_"));
    let gateway = gateway_core::error::GatewayError::from_provider(&snapshot);
    assert_eq!(gateway.diagnostic(), Some(diagnostic));
}

#[tokio::test]
async fn native_openai_rejects_foreign_harness_before_middleware_rewriting() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    let rewrites = Arc::new(Mutex::new(0_usize));
    let source = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "example-source",
            Map::from_iter([("opaque".to_owned(), json!("source-only"))]),
        )
        .unwrap(),
    ));
    let error = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", source),
            context_with_middleware(
                "req_no_foreign_rewrite",
                Arc::new(RequestRewriteMiddleware {
                    rewrites: Arc::clone(&rewrites),
                    target: json!({"model":"ignored","input":"rewritten"})
                        .as_object()
                        .unwrap()
                        .clone(),
                }),
                FastMode::Default,
            ),
        )
        .await
        .err()
        .expect("middleware cannot authorize a foreign native harness");
    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert_eq!(*rewrites.lock().unwrap(), 0);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn native_openai_rejects_capability_expanding_rewrite_before_send() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    let source = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            Map::from_iter([("input".to_owned(), json!("source-only"))]),
        )
        .unwrap()
        .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))])),
    ));
    let rewrites = Arc::new(Mutex::new(0));
    let error = match provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", source),
            context_with_middleware(
                "req_native_translate_expansion",
                Arc::new(RequestRewriteMiddleware {
                    rewrites: Arc::clone(&rewrites),
                    target: json!({
                        "model":"ignored-by-forced-model",
                        "input":"rewritten",
                        "tools":[{"type":"function", "name":"new_capability"}]
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                }),
                FastMode::Default,
            ),
        )
        .await
    {
        Ok(_) => panic!("rewrite cannot expand routed capabilities"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert_eq!(*rewrites.lock().unwrap(), 1);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn native_openai_revalidates_rewritten_transport_without_reselecting() {
    let store = Arc::new(MemoryAccountStore::default());
    let upstream = MockServer::start().await;
    store
        .seed_api_key(
            "acct_provider_contract",
            upstream.uri(),
            provider_openai::credential::ResponsesTransport::Http,
        )
        .await;
    let source = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            Map::from_iter([("input".to_owned(), json!("source-only"))]),
        )
        .unwrap()
        .with_context(Map::from_iter([("use_websocket".to_owned(), json!(true))])),
    ));
    let error = match provider(&store)
        .execute(
            planned_request("openai", source),
            context_with_middleware(
                "req_native_translate_transport",
                Arc::new(RequestRewriteMiddleware {
                    rewrites: Arc::new(Mutex::new(0)),
                    target: json!({
                        "model": "ignored-by-forced-model",
                        "input": [],
                        "store": false,
                        "generate": false
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                }),
                FastMode::Default,
            ),
        )
        .await
    {
        Ok(_) => panic!("selected HTTP account cannot satisfy rewritten WebSocket request"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), ProviderErrorKind::Unsupported);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn native_openai_claims_rewritten_session_affinity_before_send() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let source = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            Map::from_iter([("input".to_owned(), json!("source-only"))]),
        )
        .unwrap()
        .with_context(Map::from_iter([
            ("session_id".to_owned(), json!("rewritten-session")),
            ("use_websocket".to_owned(), json!(false)),
        ])),
    ));
    let stream = provider_with_affinity_and_base_url(&store, Arc::clone(&affinity), server.uri())
        .execute(
            planned_request("openai", source),
            context_with_middleware(
                "req_native_translate_affinity",
                Arc::new(RequestRewriteMiddleware {
                    rewrites: Arc::new(Mutex::new(0)),
                    target: json!({
                        "model": "ignored-by-forced-model",
                        "input": "rewritten",
                        "stream": true
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                }),
                FastMode::Default,
            ),
        )
        .await
        .expect("rewritten session should keep the selected account");
    assert_eq!(
        stream.metadata().provider_account_id().as_str(),
        "acct_provider_contract"
    );
    assert_eq!(affinity.binding_count(), 1);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn attempt_middleware_overrides_resolved_settings_and_headers() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(CAPTURE_COMPLETED_SSE),
        )
        .expect(2)
        .mount(&server)
        .await;
    let observed = Arc::new(Mutex::new(Vec::new()));
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            json!({"model":"gpt-5.6-sol", "input":"hello", "service_tier":"priority", "unknown":{"preserved":true}})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap()
        .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))])),
    ));
    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", operation),
            context_with_middleware(
                "req_native_normalize",
                Arc::new(RecordingMiddleware {
                    observed: Arc::clone(&observed),
                    replacement: ("service_tier".to_owned(), json!("priority")),
                    request_headers: vec![
                        MiddlewareHeader::new(
                            "authorization",
                            Bytes::from_static(b"Bearer plugin-override"),
                        ),
                        MiddlewareHeader::new(
                            "x-business-context",
                            Bytes::from_static(b"tenant-public"),
                        ),
                        MiddlewareHeader::new(
                            "x-business-context",
                            Bytes::from_static(b"trace-public"),
                        ),
                    ],
                }),
                FastMode::Disabled,
            ),
        )
        .await
        .unwrap();
    assert!(server.received_requests().await.unwrap().is_empty());
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    {
        let observed = observed.lock().unwrap();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0]["input"], "hello");
        assert_eq!(observed[0]["service_tier"], "default");
    }
    let requests = server.received_requests().await.unwrap();
    let sent = captured_request_body(&requests[0]);
    assert_eq!(sent["service_tier"], "priority");
    assert_eq!(
        captured_header_values(&requests[0], "authorization"),
        vec![b"Bearer plugin-override".to_vec()]
    );
    assert_eq!(sent["unknown"]["preserved"], true);
    assert_eq!(
        captured_header_values(&requests[0], "x-business-context"),
        vec![b"tenant-public".to_vec(), b"trace-public".to_vec()],
    );

    let mut overridden = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", http_generate_operation()),
            context_with_middleware(
                "req_native_header_override",
                Arc::new(RecordingMiddleware {
                    observed: Arc::default(),
                    replacement: ("service_tier".to_owned(), json!("priority")),
                    request_headers: vec![MiddlewareHeader::new(
                        "x-codex-routing-hint",
                        Bytes::from_static(b"plugin-value"),
                    )],
                }),
                FastMode::Default,
            ),
        )
        .await
        .expect("header validation remains on the cold Provider stream");
    while let Some(event) = overridden.next().await {
        event.unwrap();
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        captured_header_values(&requests[1], "x-codex-routing-hint"),
        vec![b"plugin-value".to_vec()]
    );
}

#[tokio::test]
async fn attempt_middleware_rejects_non_text_websocket_headers_before_opening() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            json!({"model":"gpt-5.4", "input":"hello"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap()
        .with_context(Map::from_iter([("use_websocket".to_owned(), json!(true))])),
    ));

    let error = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", operation),
            context_with_middleware(
                "req_native_websocket_obs_text",
                Arc::new(RecordingMiddleware {
                    observed: Arc::default(),
                    replacement: ("service_tier".to_owned(), json!("priority")),
                    request_headers: vec![MiddlewareHeader::new(
                        "x-business-context",
                        Bytes::from_static(&[0x80]),
                    )],
                }),
                FastMode::Default,
            ),
        )
        .await
        .err()
        .expect("WebSocket headers must be representable before opening");

    assert_eq!(error.kind(), ProviderErrorKind::Protocol);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn attempt_middleware_can_change_reasoning_before_native_encoding() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(CAPTURE_COMPLETED_SSE),
        )
        .expect(1)
        .mount(&server)
        .await;
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            json!({
                "model":"gpt-5.6-sol",
                "input":"hello",
                "reasoning":{"effort":"future-level","summary":"detailed"},
                "unknown":{"preserved":true}
            })
            .as_object()
            .unwrap()
            .clone(),
        )
        .unwrap()
        .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))])),
    ));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", operation),
            context_with_middleware(
                "req_native_reasoning",
                Arc::new(RecordingMiddleware {
                    observed: Arc::clone(&observed),
                    replacement: ("reasoning".to_owned(), json!({"effort":"high"})),
                    request_headers: Vec::new(),
                }),
                FastMode::Default,
            ),
        )
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }

    let requests = server.received_requests().await.unwrap();
    let body = captured_request_body(&requests[0]);
    assert_eq!(body["reasoning"], json!({"effort":"high"}));
    assert_eq!(
        body.pointer("/input/0/content/0/text"),
        Some(&json!("hello"))
    );
    assert_eq!(body["unknown"]["preserved"], true);
    assert_eq!(
        observed.lock().unwrap()[0]["reasoning"]["effort"],
        "future-level"
    );
}

#[tokio::test]
async fn responses_bill_sent_model_and_preserve_returned_model() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    let body = concat!(
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_model\",\"model\":\"gpt-created\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_model\",\"model\":\"gpt-6-sol\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":100,\"output_tokens\":10,\"input_tokens_details\":{\"cached_tokens\":25},\"total_tokens\":110}}}\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .expect(1)
        .mount(&server)
        .await;
    let provider = provider_with_base_url(&store, server.uri());
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            json!({"model":"gpt-5.6-sol","input":"hello"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap()
        .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))])),
    ));
    let mut stream = provider
        .execute(
            planned_request("openai", operation),
            context("req_model", CancellationToken::new()),
        )
        .await
        .unwrap();
    let mut returned = None;
    let mut costs = Vec::new();
    while let Some(event) = stream.next().await {
        let event = event.expect("upstream response");
        for fact in event.canonical_facts() {
            if let GatewayEvent::CalculatedCost(cost) = fact {
                costs.push(cost.total().amount().scaled());
            }
        }
        if let Some(wire) = event.wire_event()
            && wire.data().get("type").and_then(Value::as_str) == Some("response.completed")
        {
            returned = wire
                .data()
                .pointer("/response/model")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
    }
    let requests = server.received_requests().await.expect("upstream requests");
    assert_eq!(captured_request_body(&requests[0])["model"], "gpt-5.4");
    assert_eq!(costs, vec![3_437_500]);
    assert_eq!(returned.as_deref(), Some("gpt-6-sol"));
}

#[tokio::test]
async fn websocket_bills_sent_model_and_preserves_response_metadata() {
    for metadata_type in ["response.metadata", "codex.response.metadata"] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_provider_contract").await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let base_url = format!("http://{}", listener.local_addr().expect("address"));
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept WebSocket");
            let mut websocket = accept_codex_test_websocket(socket).await;
            let request = websocket.next().await.expect("request").expect("frame");
            let request: Value =
                serde_json::from_str(request.to_text().expect("text")).expect("request JSON");
            assert_eq!(request["model"], "gpt-5.4");
            for event in [
                json!({"type":"response.created","response":{"id":"resp_model","model":"gpt-created"}}),
                json!({"type":metadata_type,"headers":{"X-OpenAI-Model":["gpt-server-report"]}}),
                json!({"type":"response.completed","response":{"id":"resp_model","model":"gpt-6-astra","status":"completed","output":[],"usage":{"input_tokens":100,"output_tokens":10,"input_tokens_details":{"cached_tokens":25},"total_tokens":110}}}),
            ] {
                websocket
                    .send(Message::Text(event.to_string().into()))
                    .await
                    .expect("response");
            }
        });
        let payload = ProtocolPayload::json_object(
            "openai",
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.6-sol")),
                ("input".to_owned(), json!("hello")),
            ]),
        )
        .expect("payload")
        .with_context(Map::from_iter([("use_websocket".to_owned(), json!(true))]));
        let mut stream = provider_with_base_url(&store, base_url)
            .execute(
                planned_request(
                    "openai",
                    Operation::Generate(GenerateRequest::from_protocol_payload(payload)),
                ),
                context("req_ws_model", CancellationToken::new()),
            )
            .await
            .expect("provider stream");
        let mut returned = None;
        let mut costs = Vec::new();
        while let Some(event) = stream.next().await {
            let event = event.expect("provider event");
            for fact in event.canonical_facts() {
                if let GatewayEvent::CalculatedCost(cost) = fact {
                    costs.push(cost.total().amount().scaled());
                }
            }
            if let Some(wire) = event.wire_event()
                && wire.data().get("type").and_then(Value::as_str) == Some("response.completed")
            {
                returned = wire
                    .data()
                    .pointer("/response/model")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }
        server.await.expect("server task");
        assert_eq!(costs, vec![3_437_500]);
        assert_eq!(returned.as_deref(), Some("gpt-6-astra"));
    }
}

#[tokio::test]
async fn selected_proxy_location_overrides_global_and_reloads_without_mutating_client_payload() {
    use gateway_core::account::{OutboundProxy, RequestLocation};
    let store = Arc::new(MemoryAccountStore::default());
    let account_id = "acct_provider_contract";
    create_account(&store, account_id).await;
    let first_proxy = MockServer::start().await;
    let second_proxy = MockServer::start().await;
    for proxy in [&first_proxy, &second_proxy] {
        Mock::given(method("POST"))
            .and(path("/codex/responses"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(CAPTURE_COMPLETED_SSE),
            )
            .mount(proxy)
            .await;
    }
    // 目标不可解析；收到请求证明使用的是账号代理，而非测试机默认出口
    let provider = provider_with_base_url(&store, "http://upstream.invalid".to_owned());
    let original = json!({"model":"gpt-5.4", "request_country":"CA", "input":[
        {"role":"user", "content":[{"type":"input_text", "text":"<environment_context><timezone>UTC</timezone></environment_context>"}], "internal_chat_message_metadata_passthrough":{"content_item_kinds":["environments.environment_context"], "create_time":1789293131.822}},
        {"role":"user", "content":[{"type":"input_text", "text":"<environment_context><timezone>UTC</timezone></environment_context>"}], "internal_chat_message_metadata_passthrough":{"content_item_kinds":["user.text"]}},
        {"role":"user", "content":[{"type":"input_text", "text":"<environment_context><timezone>UTC</timezone></environment_context>"}]},
        {"role":"developer", "content":[{"type":"input_text", "text":"<codex_apps_client_time_context><timezone>UTC</timezone></codex_apps_client_time_context>"}], "internal_chat_message_metadata_passthrough":{"content_item_kinds":["additional_content.codex_apps_client_time_context"]}},
        {"role":"developer", "content":[{"type":"input_text", "text":"<codex_apps_client_time_context><timezone>UTC</timezone></codex_apps_client_time_context>"}]}
    ], "tools":[{"type":"web_search"}]});
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", original.as_object().unwrap().clone())
            .unwrap()
            .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))])),
    ));
    for (index, (proxy, location, global_enabled, expected_country, expected)) in [
        (&first_proxy, Some(json!({"country":"JP", "region":"Tokyo", "city":"Tokyo", "timezone":"Asia/Tokyo"})), true, Some("JP"), Some("Asia/Tokyo")),
        (&second_proxy, Some(json!({"country":"US", "region":"New York", "city":"New York", "timezone":"America/New_York"})), true, Some("US"), Some("America/New_York")),
        (&second_proxy, None, true, Some("NZ"), Some("Pacific/Auckland")),
        (&second_proxy, None, false, None, None),
        (&first_proxy, Some(json!({"country":"JP", "region":"Tokyo", "city":"Tokyo", "timezone":"Asia/Tokyo"})), false, Some("JP"), Some("Asia/Tokyo")),
    ].into_iter().enumerate() {
        let location = location.map(|value| serde_json::from_value::<RequestLocation>(value).unwrap());
        store.set_egress(account_id, Some(OutboundProxy::parse(&proxy.uri()).unwrap()), location);
        let mut stream = Arc::clone(&provider).execute(planned_request("openai", operation.clone()), context_with_request_settings(&format!("req_proxy_location_{index}"), account_id, global_enabled.then(global_request_location), None, OpenAiRequestCountry::FollowLocation {})).await.expect("prepare");
        while let Some(event) = stream.next().await { event.expect("proxy response"); }
        let requests = proxy.received_requests().await.unwrap();
        let body = captured_request_body(requests.last().expect("request reached selected proxy"));
        assert_eq!(body.get("request_country"), Some(&json!(expected_country)));
        assert_eq!(body.pointer("/tools/0/user_location/timezone"), expected.map(|timezone| json!(timezone)).as_ref());
        let expected = expected.unwrap_or("UTC");
        assert_eq!(body.pointer("/input/0/content/0/text"), Some(&json!(format!("<environment_context><timezone>{expected}</timezone></environment_context>"))));
        assert_eq!(body.pointer("/input/1/content/0/text"), original.pointer("/input/1/content/0/text"));
        assert_eq!(body.pointer("/input/2/content/0/text"), body.pointer("/input/0/content/0/text"));
        assert_eq!(body.pointer("/input/3/content/0/text"), Some(&json!(format!("<codex_apps_client_time_context><timezone>{expected}</timezone></codex_apps_client_time_context>"))));
        assert_eq!(body.pointer("/input/4/content/0/text"), body.pointer("/input/3/content/0/text"));
        assert_eq!(body.pointer("/input/0/internal_chat_message_metadata_passthrough/create_time"), Some(&json!(1789293131.822)));
    }
    assert_eq!(first_proxy.received_requests().await.unwrap().len(), 2);
    assert_eq!(second_proxy.received_requests().await.unwrap().len(), 3);
}

const OFFICIAL_FIXTURE: &[u8] =
    include_bytes!("../../transport/fixtures/official_models_snapshot.json");

#[tokio::test]
async fn cache_breakpoints_are_omitted_only_at_codex_oauth_input_boundaries() {
    let marker = json!({"mode":"explicit"});
    let original = json!({
        "model":"gpt-5.4","stream":true,"store":false,
        "prompt_cache_options":{"ttl":"1h"},
        "client_metadata":{"extension":{"prompt_cache_breakpoint":marker}},
        "tools":[{"type":"function","name":"echo","parameters":{
            "type":"object","properties":{"prompt_cache_breakpoint":{"type":"boolean"}}
        }}],
        "input":[
            {"role":"user","prompt_cache_breakpoint":marker,"content":[
                {"type":"input_text","text":"one","prompt_cache_breakpoint":marker},
                {"type":"input_text","prompt_cache_breakpoint":null,"text":"two",
                 "extension":{"prompt_cache_breakpoint":marker}}
            ]},
            {"type":"function_call","call_id":"call_1","name":"echo","arguments":"{\"prompt_cache_breakpoint\":true}"},
            {"type":"function_call_output","call_id":"call_1","output":[
                {"type":"input_text","text":"{\"ok\":true}","prompt_cache_breakpoint":marker},
                {"type":"input_image","image_url":"data:image/png;base64,AA=="},
                {"type":"input_text","text":"result","extension":{"keep":true}}
            ]},
            {"type":"message","role":"user","content":"literal","prompt_cache_breakpoint":marker},
            {"type":"future_item","output":{"prompt_cache_breakpoint":marker},"content":[null,"literal"]},
            "opaque"
        ]
    });
    let mut oauth_input = original["input"].clone();
    for path in ["/0", "/0/content/0", "/0/content/1", "/2/output/0", "/3"] {
        oauth_input
            .pointer_mut(path)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .shift_remove("prompt_cache_breakpoint");
    }
    for api_key in [false, true] {
        for websocket in [false, true] {
            let sent =
                capture_downstream_request(original.clone(), api_key, websocket, false).await;
            let expected = if api_key {
                &original["input"]
            } else {
                &oauth_input
            };
            assert_eq!(sent["input"].to_string(), expected.to_string());
            for path in [
                "/tools",
                "/client_metadata/extension",
                "/prompt_cache_options",
            ] {
                assert_eq!(sent.pointer(path), original.pointer(path));
            }
        }
    }
}

#[tokio::test]
async fn replay_compatibility_should_remove_only_reasoning_status_on_both_transports() {
    let call_id = format!("call_{}", "x".repeat(102));
    let input = json!([
        {"type":"message","role":"user","status":"completed","content":[{"type":"input_text","text":"hello"}]},
        {"type":"reasoning","id":"rs_replay","status":"completed","summary":[],"content":[],"encrypted_content":"test-cipher","extension":{"status":"keep","content":[1]}},
        {"type":"function_call","call_id":call_id,"name":"echo","arguments":"{}","status":"completed"},
        {"type":"function_call_output","call_id":call_id,"output":{"status":"keep","content":[1]},"status":"completed"},
        {"type":"tool_search_output","call_id":"call_search","status":"completed","tools":[]},
        {"type":"reasoning","status":"in_progress","summary":[],"encrypted_content":"second-test-cipher"},
        {"type":"future_item","status":"keep","content":[1]},
        "opaque-item"
    ]);
    let mut expected = input.clone();
    for index in [1, 5] {
        expected[index]
            .as_object_mut()
            .unwrap()
            .shift_remove("status");
    }
    for websocket in [false, true] {
        let actual = capture_replay_compatibility_request(input.clone(), false, websocket).await;
        // 比较序列化结果，同时保护未修改字段的顺序
        assert_eq!(actual["input"].to_string(), expected.to_string());
    }
}

#[tokio::test]
async fn replay_compatibility_should_keep_encrypted_history_when_removing_nonempty_content() {
    let input = json!([
        {"type":"reasoning","id":"rs_replay","summary":[{"type":"summary_text","text":"keep summary"}],"content":[{"type":"reasoning_text","text":"synthetic replay"}],"encrypted_content":"test-cipher","extension":9007199254740993_u64},
        {"type":"compaction","id":"cmp_replay","content":[{"type":"text","text":"keep compaction"}],"encrypted_content":"compaction-test-cipher"},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"keep answer"}]}
    ]);
    let mut expected = input.clone();
    expected[0].as_object_mut().unwrap().shift_remove("content");
    for websocket in [false, true] {
        let actual = capture_replay_compatibility_request(input.clone(), false, websocket).await;
        assert_eq!(actual["input"].to_string(), expected.to_string());
    }
}

#[tokio::test]
async fn replay_compatibility_should_preserve_plaintext_only_and_unrecognized_content_shapes() {
    let input = json!([
        {"type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text":"only history"}]},
        {"type":"reasoning","summary":[],"content":[1],"encrypted_content":""},
        {"type":"reasoning","summary":[],"content":[1],"encrypted_content":"  "},
        {"type":"reasoning","summary":[],"content":[1],"encrypted_content":null},
        {"type":"reasoning","summary":[],"content":[1],"encrypted_content":42},
        {"type":"reasoning","summary":[],"content":{"status":"keep"},"encrypted_content":"test-cipher"},
        {"type":"reasoning","summary":[],"content":"keep","encrypted_content":"test-cipher"}
    ]);
    for websocket in [false, true] {
        let actual = capture_replay_compatibility_request(input.clone(), false, websocket).await;
        assert_eq!(actual["input"].to_string(), input.to_string());
    }
}

#[tokio::test]
async fn replay_compatibility_should_leave_normal_official_history_unchanged() {
    let input = json!([
        {"type":"reasoning","id":"rs_empty","summary":[],"content":[],"encrypted_content":"test-cipher"},
        {"type":"reasoning","id":"rs_null","summary":[],"content":null,"encrypted_content":"test-cipher"},
        {"type":"reasoning","id":"rs_absent","summary":[],"encrypted_content":"test-cipher"},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"do not change status/content"}]},
        {"type":"custom_tool_call","call_id":"call_custom","status":"completed","name":"custom","input":"keep"},
        {"type":"tool_search_call","call_id":"call_search","status":"completed","arguments":{}},
        {"type":"mcp_call","status":"completed","output":"keep"},
        {"summary":[],"content":[1],"status":"keep"},
        {"type":"future_item","content":[1],"status":"keep"},
        null,
        "opaque-item"
    ]);
    for websocket in [false, true] {
        let actual = capture_replay_compatibility_request(input.clone(), false, websocket).await;
        assert_eq!(actual["input"].to_string(), input.to_string());
    }
}

#[tokio::test]
async fn replay_compatibility_should_omit_only_unreferenced_inline_message_ids() {
    let input = json!([
        {"type":"item_reference","id":"item_before"},
        {"type":"message","id":"item_standalone","role":"assistant","phase":"final_answer",
         "content":[{"type":"output_text","text":"done"}]},
        {"type":"message","id":"item_before","role":"assistant","content":"first"},
        {"type":"message","id":"item_after","role":"user","content":"second"},
        {"type":"message","id":"item_implicit","role":"developer","content":"instructions"},
        {"type":"item_reference","id":"item_after"},
        {"id":"item_implicit"},
        {"type":"message","id":"msg_valid","role":"assistant","content":"answer"},
        {"type":"message","id":"item_no_content","role":"assistant","content":[]},
        {"type":"message","id":"item_encrypted","role":"assistant","content":"summary","encrypted_content":"opaque"},
        {"type":"message","id":"item_opaque_part","role":"assistant","content":[{"type":"encrypted_content","encrypted_content":"opaque"}]},
        {"type":"message","id":"item_image","role":"user","content":[{"type":"input_image","file_id":"file_example"}]},
        {"type":"agent_message","id":"item_agent","content":[{"type":"encrypted_content","encrypted_content":"opaque"}]},
        {"type":"function_call","id":"item_call","call_id":"call_example","name":"echo","arguments":"{}"}
    ]);
    let mut expected = input.clone();
    expected[1].as_object_mut().unwrap().shift_remove("id");
    for websocket in [false, true] {
        let actual = capture_replay_compatibility_request(input.clone(), false, websocket).await;
        assert_eq!(actual["input"].to_string(), expected.to_string());
    }
}

#[tokio::test]
async fn replay_compatibility_should_not_apply_codex_rules_to_api_key_accounts() {
    let input = json!([
        {"type":"reasoning","id":"rs_api","status":"completed","summary":[],
         "content":[{"type":"reasoning_text","text":"API-specific history"}],"encrypted_content":"test-cipher"},
        {"type":"message","id":"item_standalone","role":"assistant","content":"answer"}
    ]);
    for websocket in [false, true] {
        let actual = capture_replay_compatibility_request(input.clone(), true, websocket).await;
        assert_eq!(actual["input"].to_string(), input.to_string());
    }
}

#[tokio::test]
async fn replay_compatibility_should_preserve_non_array_input_without_guessing() {
    for input in [
        Value::Null,
        json!({"type":"reasoning","status":"keep"}),
        json!(7),
    ] {
        let actual = capture_replay_compatibility_request(input.clone(), false, false).await;
        assert_eq!(actual["input"], input);
    }
}

async fn capture_replay_compatibility_request(
    input: Value,
    api_key: bool,
    websocket: bool,
) -> Value {
    let original = json!({
        "model":"gpt-5.4","store":false,"stream":true,"input":input,
        "instructions":"Preserve the original instructions.",
        "tools":[{"type":"function","name":"echo","parameters":{"type":"object","properties":{"status":{"type":"string"},"content":{"type":"array"}}}}],
        "future_field":{"status":"keep","content":[1]},
        "client_metadata":{"extension":{"status":"keep","content":[1]}}
    });
    let actual = capture_downstream_request(original.clone(), api_key, websocket, false).await;
    for field in ["model", "store", "instructions", "tools", "future_field"] {
        assert_eq!(
            actual[field].to_string(),
            original[field].to_string(),
            "unexpected change in {field}"
        );
    }
    assert_eq!(
        actual["client_metadata"]["extension"],
        original["client_metadata"]["extension"]
    );
    actual
}

async fn capture_downstream_request(
    original: Value,
    api_key: bool,
    websocket: bool,
    lite: bool,
) -> Value {
    capture_downstream_with_settings(
        original,
        api_key,
        websocket,
        lite,
        None,
        Default::default(),
        None,
    )
    .await
}

async fn capture_downstream_with_settings(
    original: Value,
    api_key: bool,
    websocket: bool,
    lite: bool,
    location: Option<gateway_core::account::RequestLocation>,
    country: OpenAiRequestCountry,
    catalog: Option<Value>,
) -> Value {
    let http = MockServer::start().await;
    let (base_url, websocket_server) = if websocket {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let task =
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut websocket = accept_codex_test_websocket(stream).await;
                let frame = websocket.next().await.unwrap().unwrap();
                let body: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                websocket.send(Message::Text(json!({
                "type":"response.completed","response":{
                    "id":"resp_replay","model":"gpt-5.4","status":"completed","output":[],
                    "usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}
                }
            }).to_string().into())).await.unwrap();
                body
            });
        (base_url, Some(task))
    } else {
        Mock::given(method("POST"))
            .and(path(if api_key {
                "/responses"
            } else {
                "/codex/responses"
            }))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(CAPTURE_COMPLETED_SSE, "text/event-stream"),
            )
            .expect(1)
            .mount(&http)
            .await;
        (http.uri(), None)
    };
    let store = Arc::new(MemoryAccountStore::default());
    if api_key {
        store
            .seed_api_key(
                "acct_provider_contract",
                base_url.clone(),
                if websocket {
                    provider_openai::credential::ResponsesTransport::PreferWebsocket
                } else {
                    provider_openai::credential::ResponsesTransport::Http
                },
            )
            .await;
    } else {
        create_account(&store, "acct_provider_contract").await;
    }
    let mut generate = GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", original.as_object().unwrap().clone())
            .unwrap()
            .with_context(Map::from_iter([
                ("use_websocket".to_owned(), json!(websocket)),
                (
                    "responses_lite".to_owned(),
                    json!(if lite { "true" } else { "false" }),
                ),
            ])),
    );
    if original.get("generate") == Some(&Value::Bool(false)) {
        // 此夹具未装配会话身份服务，预热需要已有会话才能建立池化连接
        generate = generate.with_provider_session_state(
            ProviderSessionState::new(
                "openai",
                json!({
                    "account_id":"acct_provider_contract",
                    "conversation_id":"capture-prewarm",
                    "continuation_scope":"persisted"
                })
                .as_object()
                .unwrap()
                .clone(),
            )
            .unwrap(),
        );
    }
    let operation = Operation::Generate(generate);
    let provider = if let Some(catalog) = catalog {
        seed_account_catalog(&store, "acct_provider_contract", u8::from(api_key), catalog).await;
        provider_with_catalog_and_base_url(&store, base_url).await
    } else {
        provider_with_base_url(&store, base_url)
    };
    let mut stream = provider
        .execute(
            planned_request("openai", operation),
            context_with_request_settings(
                "req_replay_compatibility",
                "acct_provider_contract",
                location,
                None,
                country,
            ),
        )
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        event.expect("successful upstream completion");
    }
    if let Some(server) = websocket_server {
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap()
    } else {
        let requests = http.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            1,
            "compatibility must run before the first send, without retry"
        );
        captured_request_body(&requests[0])
    }
}

const CAPTURE_COMPLETED_SSE: &str = concat!(
    "event: response.completed\n",
    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_scope_capture\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n"
);

#[derive(Clone, Default)]
struct CapturedLogs {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl CapturedLogs {
    fn json_events(&self) -> Vec<Value> {
        let bytes = self.bytes.lock().expect("captured logs lock").clone();
        String::from_utf8(bytes)
            .expect("captured logs are UTF-8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("captured log is JSON"))
            .collect()
    }
}

impl<'writer> MakeWriter<'writer> for CapturedLogs {
    type Writer = Self;

    fn make_writer(&'writer self) -> Self::Writer {
        self.clone()
    }
}

impl Write for CapturedLogs {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.bytes
            .lock()
            .map_err(|_| io::Error::other("captured logs lock poisoned"))?
            .extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn selected_account_log_fields<'events>(
    events: &'events [Value],
    request_id: &str,
) -> &'events Map<String, Value> {
    events
        .iter()
        .find_map(|event| {
            let fields = event.get("fields")?.as_object()?;
            (fields.get("message").and_then(Value::as_str) == Some("OpenAI account selected")
                && fields.get("request_id").and_then(Value::as_str) == Some(request_id))
            .then_some(fields)
        })
        .unwrap_or_else(|| {
            panic!("OpenAI account selection log for {request_id}; captured events: {events:#?}")
        })
}

fn wire_profile() -> CodexWireProfileState {
    CodexWireProfileState::new(CodexWireProfile {
        client_kind: provider_openai::profile::selection::ClientKind::Desktop,
        originator: "codex_cli_rs".to_owned(),
        codex_version: "0.144.0".to_owned(),
        desktop_version: "1.0.0".to_owned(),
        desktop_build: "1".to_owned(),
        chromium_major: None,
        os_type: "linux".to_owned(),
        os_version: "6.8".to_owned(),
        arch: "x86_64".to_owned(),
        terminal: "provider-contract".to_owned(),
        passthrough: false,
        exact_user_agent: None,
        installation_seed: None,
        residency: None,
        account_routing_override: None,
        verified_at: Utc::now(),
    })
}

fn provider(store: &Arc<MemoryAccountStore>) -> Arc<CodexProvider> {
    provider_with_affinity(store, Arc::new(MemorySessionAffinity::default()))
}

fn provider_with_affinity(
    store: &Arc<MemoryAccountStore>,
    session_affinity: Arc<MemorySessionAffinity>,
) -> Arc<CodexProvider> {
    provider_with_affinity_and_base_url(store, session_affinity, OFFICIAL_CODEX_BASE_URL.to_owned())
}

pub(super) fn provider_with_base_url(
    store: &Arc<MemoryAccountStore>,
    base_url: String,
) -> Arc<CodexProvider> {
    provider_with_base_url_and_retry_budget(
        store,
        base_url,
        u32::try_from(DEFAULT_STREAM_MAX_RETRIES).expect("default retry budget fits u32"),
    )
}

fn provider_with_base_url_and_retry_budget(
    store: &Arc<MemoryAccountStore>,
    base_url: String,
    stream_max_retries: u32,
) -> Arc<CodexProvider> {
    provider_and_quota_with_affinity_and_base_url_and_leases(
        store,
        Arc::new(MemorySessionAffinity::default()),
        base_url,
        Arc::new(TestLeaseCoordinator::default()),
        stream_max_retries,
    )
    .0
}

fn provider_with_leases(
    store: &Arc<MemoryAccountStore>,
    leases: Arc<TestLeaseCoordinator>,
) -> Arc<CodexProvider> {
    provider_with_affinity_and_base_url_and_leases(
        store,
        Arc::new(MemorySessionAffinity::default()),
        OFFICIAL_CODEX_BASE_URL.to_owned(),
        leases,
    )
}

fn provider_with_affinity_and_base_url(
    store: &Arc<MemoryAccountStore>,
    session_affinity: Arc<MemorySessionAffinity>,
    base_url: String,
) -> Arc<CodexProvider> {
    provider_with_affinity_and_base_url_and_leases(
        store,
        session_affinity,
        base_url,
        Arc::new(TestLeaseCoordinator::default()),
    )
}

pub(super) fn provider_with_affinity_and_base_url_and_leases(
    store: &Arc<MemoryAccountStore>,
    session_affinity: Arc<MemorySessionAffinity>,
    base_url: String,
    leases: Arc<TestLeaseCoordinator>,
) -> Arc<CodexProvider> {
    provider_and_quota_with_affinity_and_base_url_and_leases(
        store,
        session_affinity,
        base_url,
        leases,
        u32::try_from(DEFAULT_STREAM_MAX_RETRIES).expect("default retry budget fits u32"),
    )
    .0
}

fn provider_and_quota_with_affinity_and_base_url_and_leases(
    store: &Arc<MemoryAccountStore>,
    session_affinity: Arc<MemorySessionAffinity>,
    base_url: String,
    leases: Arc<TestLeaseCoordinator>,
    stream_max_retries: u32,
) -> (Arc<CodexProvider>, Arc<CodexCredentialQuotaService>) {
    let (provider, quota, _, _) = provider_and_quota_with_runtime_ports(
        store,
        session_affinity,
        base_url,
        leases,
        stream_max_retries,
        Arc::new(MemoryCooldownPort::new()),
        crate::support::runtime_policy(),
    );
    (provider, quota)
}

async fn provider_with_catalog_and_base_url(
    store: &Arc<MemoryAccountStore>,
    base_url: String,
) -> Arc<CodexProvider> {
    provider_and_quota_with_catalog(
        store,
        Arc::new(MemorySessionAffinity::default()),
        base_url,
        Arc::new(TestLeaseCoordinator::default()),
        u32::try_from(DEFAULT_STREAM_MAX_RETRIES).unwrap(),
    )
    .await
    .0
}

async fn provider_and_quota_with_catalog(
    store: &Arc<MemoryAccountStore>,
    session_affinity: Arc<MemorySessionAffinity>,
    base_url: String,
    leases: Arc<TestLeaseCoordinator>,
    stream_max_retries: u32,
) -> (Arc<CodexProvider>, Arc<CodexCredentialQuotaService>) {
    let (provider, quota, _, catalog) = provider_and_quota_with_runtime_ports(
        store,
        session_affinity,
        base_url,
        leases,
        stream_max_retries,
        Arc::new(MemoryCooldownPort::new()),
        crate::support::runtime_policy(),
    );
    catalog
        .refresh_catalogs()
        .await
        .expect("background catalog");
    (provider, quota)
}

fn provider_and_quota_with_runtime_ports(
    store: &Arc<MemoryAccountStore>,
    session_affinity: Arc<MemorySessionAffinity>,
    base_url: String,
    leases: Arc<TestLeaseCoordinator>,
    stream_max_retries: u32,
    cooldowns: Arc<MemoryCooldownPort>,
    policy: Arc<dyn gateway_core::provider_ports::ProviderRuntimePolicyPort>,
) -> (
    Arc<CodexProvider>,
    Arc<CodexCredentialQuotaService>,
    Arc<CodexWebSocketPool>,
    Arc<CodexCredentialCatalogService>,
) {
    provider_with_socket_pool(
        store,
        (session_affinity, Arc::new(CodexWebSocketPool::default())),
        base_url,
        leases,
        stream_max_retries,
        cooldowns,
        policy,
    )
}

fn provider_with_socket_pool(
    store: &Arc<MemoryAccountStore>,
    (session_affinity, websocket_pool): (Arc<MemorySessionAffinity>, Arc<CodexWebSocketPool>),
    base_url: String,
    leases: Arc<TestLeaseCoordinator>,
    stream_max_retries: u32,
    cooldowns: Arc<MemoryCooldownPort>,
    policy: Arc<dyn gateway_core::provider_ports::ProviderRuntimePolicyPort>,
) -> (
    Arc<CodexProvider>,
    Arc<CodexCredentialQuotaService>,
    Arc<CodexWebSocketPool>,
    Arc<CodexCredentialCatalogService>,
) {
    let profile = wire_profile();
    let http = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("client");
    let catalog = Arc::new(CodexCredentialCatalogService::new(
        store.repository(),
        profile.clone(),
        http.clone(),
        base_url.clone(),
        catalog_cache(),
        crate::support::runtime_policy(),
    ));
    let quota = Arc::new(CodexCredentialQuotaService::new(
        store.repository(),
        profile.clone(),
        http.clone(),
        base_url.clone(),
        cooldowns.clone(),
        policy,
        Default::default(),
    ));
    let account_feedback = Arc::new(AccountFeedbackStats::default());
    let selector = Arc::new(CodexCredentialSelector::new(
        ProviderKind::new("openai").expect("provider"),
        store.repository(),
        leases,
        session_affinity,
        Arc::new(MemorySessionExclusions::default()),
        Arc::clone(&quota),
        Arc::clone(&catalog),
        cooldowns,
        Arc::clone(&account_feedback),
        CodexCookiePolicy::official().expect("cookie policy"),
        store.clone(),
    ));

    let provider = CodexProvider::new(
        selector,
        Arc::clone(&catalog),
        Arc::clone(&quota),
        account_feedback,
        http,
        profile,
        base_url,
        Arc::clone(&websocket_pool),
        stream_max_retries,
    )
    .expect("official OpenAI provider");
    (Arc::new(provider), quota, websocket_pool, catalog)
}

pub(super) async fn create_account(store: &Arc<MemoryAccountStore>, id: &str) {
    create_account_with_enabled(store, id, true).await;
}

async fn create_account_with_enabled(store: &Arc<MemoryAccountStore>, id: &str, enabled: bool) {
    store
        .seed_oauth_credential(ImportCodexOAuthCredential {
            account_id: id.to_owned(),
            name: id.to_owned(),
            secret: secret(&format!("at-{id}")),
            verified_account: profile(&format!("chatgpt-{id}")),
            next_refresh_at: Some(Utc::now() + chrono::Duration::minutes(30)),
            enabled,
        })
        .await;
}

fn generate_operation() -> Operation {
    Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                ("input".to_owned(), json!("hello")),
            ]),
        )
        .expect("OpenAI payload"),
    ))
}

pub(super) fn generate_with_session_context(
    session_id: &str,
    thread_id: Option<&str>,
    turn_metadata: Option<&str>,
) -> GenerateRequest {
    let mut body = Map::from_iter([
        ("model".to_owned(), json!("gpt-5.4")),
        ("input".to_owned(), json!("hello")),
        ("session_id".to_owned(), json!(session_id)),
    ]);
    if let Some(thread_id) = thread_id {
        body.insert("thread_id".to_owned(), json!(thread_id));
    }
    if let Some(turn_metadata) = turn_metadata {
        body.insert("turnMetadata".to_owned(), json!(turn_metadata));
    }
    GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", body).expect("OpenAI payload"),
    )
}

fn generate_with_persisted_session_context(
    account_id: &str,
    conversation_id: &str,
    session_id: &str,
    thread_id: &str,
) -> GenerateRequest {
    // 传输测试独立运行根线程；session-id 保留为缓存路由身份，正文给出逻辑根线程身份
    let request = generate_with_session_context(thread_id, Some(thread_id), None);
    GenerateRequest::from_protocol_payload(request.protocol_payload().clone().with_context(
        Map::from_iter([("session_id".to_owned(), json!(session_id))]),
    ))
    .with_provider_session_state(
        ProviderSessionState::new(
            "openai",
            Map::from_iter([
                ("account_id".to_owned(), json!(account_id)),
                ("conversation_id".to_owned(), json!(conversation_id)),
                ("continuation_scope".to_owned(), json!("persisted")),
            ]),
        )
        .expect("provider session state"),
    )
}

fn http_generate_operation() -> Operation {
    let payload = ProtocolPayload::json_object(
        "openai",
        Map::from_iter([
            ("model".to_owned(), json!("gpt-5.4")),
            ("input".to_owned(), json!("hello")),
        ]),
    )
    .expect("OpenAI payload")
    .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))]));
    Operation::Generate(GenerateRequest::from_protocol_payload(payload))
}

pub(super) fn planned_request(provider_name: &str, operation: Operation) -> ProviderRequest {
    planned_request_for_model(provider_name, operation, "gpt-5.4")
}

fn planned_request_for_model(
    provider_name: &str,
    operation: Operation,
    model: &str,
) -> ProviderRequest {
    planned_request_with_presentation(provider_name, operation, model, None)
}

fn planned_request_with_presentation(
    provider_name: &str,
    operation: Operation,
    model: &str,
    presentation: Option<gateway_core::routing::ModelPresentation>,
) -> ProviderRequest {
    let provider = ProviderKind::new(provider_name).expect("provider");
    let upstream_model = UpstreamModelId::new(model).expect("upstream model");
    let public_model = PublicModelId::new(upstream_model.as_str()).expect("public model");
    let account_scope = Arc::new(FrozenAccountScope::new(
        Arc::new(RuntimeAccountDirectory::new(BTreeMap::from([(
            ProviderAccountId::new("acct_provider_contract").expect("account"),
            RuntimeAccount::new(provider.clone(), BTreeSet::new()),
        )]))),
        ClientRoutingScope::all_accounts(),
    ));
    let mut capabilities = ModelCapabilities::new(BTreeSet::from([operation.kind()]), Some(32_000))
        .with_upstream_feature_validation();
    if let Operation::Generate(request) = &operation
        && let Some(tier) = request.daybreak()
    {
        capabilities = capabilities
            .with_generation_protocol(gateway_protocol::openai::OPENAI_PROTOCOL)
            .with_feature(
                gateway_core::operation::Feature::Daybreak(tier),
                gateway_core::routing::SupportLevel::Native,
            );
    }
    let mut catalog_model = ProviderModel::new(provider.clone(), upstream_model, capabilities);
    if let Some(presentation) = presentation {
        catalog_model = catalog_model.with_presentation(presentation);
    }
    let snapshot = RuntimeSnapshot::new(
        ConfigRevision::new(1).expect("revision"),
        gateway_core::settings::SettingsValues::new(2, "smart", Default::default(), None, None),
        vec![provider],
        vec![catalog_model],
        Vec::new(),
    )
    .expect("snapshot");
    let plan = snapshot
        .plan(
            &public_model,
            &operation,
            account_scope,
            &RoutingContext::default(),
        )
        .expect("routing plan");

    ProviderRequest::new(operation, plan.candidates()[0].clone())
}

pub(super) fn planned_provider_endpoint_request(
    provider_name: &str,
    operation: Operation,
) -> ProviderRequest {
    let provider = ProviderKind::new(provider_name).expect("provider");
    let account_scope = Arc::new(FrozenAccountScope::new(
        Arc::new(RuntimeAccountDirectory::new(BTreeMap::from([(
            ProviderAccountId::new("acct_provider_contract").expect("account"),
            RuntimeAccount::new(provider.clone(), BTreeSet::new()),
        )]))),
        ClientRoutingScope::all_accounts(),
    ));
    let snapshot = RuntimeSnapshot::new(
        ConfigRevision::new(1).expect("revision"),
        gateway_core::settings::SettingsValues::new(2, "smart", Default::default(), None, None),
        vec![provider.clone()],
        Vec::new(),
        Vec::new(),
    )
    .expect("snapshot");
    let plan = snapshot
        .plan_provider_endpoint(
            &provider,
            None,
            &operation,
            account_scope,
            &RoutingContext::default(),
        )
        .expect("provider endpoint routing plan");

    ProviderRequest::new(operation, plan.candidates()[0].clone())
}

fn contract_account_scope() -> Arc<FrozenAccountScope> {
    let provider = ProviderKind::new("openai").expect("provider");
    let accounts = [
        "acct_abrupt_disconnect",
        "acct_affinity",
        "acct_affinity_switch_a",
        "acct_affinity_switch_b",
        "acct_atomic_failure",
        "acct_bare_atomic_failure",
        "acct_bounded_replay_grace",
        "acct_bounded_session_state",
        "acct_capacity_busy",
        "acct_client_history",
        "acct_completed_affinity",
        "acct_continuation_prefetch",
        "acct_disabled_scheduling",
        "acct_first_event_latency",
        "acct_guardian",
        "acct_header_new",
        "acct_header_old",
        "acct_header_same",
        "acct_http_sse_exhausted",
        "acct_local_affinity",
        "acct_metadata_new",
        "acct_metadata_old",
        "acct_unknown_continuation",
        "acct_unknown_turn_state",
        "acct_prefetch_limit",
        "acct_presentation",
        "acct_provider_contract",
        "acct_scope_new",
        "acct_scope_old",
        "acct_scope_same",
        "acct_semantic_failure",
        "acct_session_affinity",
        "acct_subagent_a",
        "acct_subagent_b",
        "acct_success_exhausted",
        "acct_thread_spawn_affinity",
        "acct_truncated_stream",
        "acct_usage_limit_request_path",
        "acct_websocket_close",
        "acct_websocket_fast_path",
        "acct_websocket_busy_replay",
        "acct_websocket_metadata_close",
        "acct_websocket_turn_state",
        "acct_ws_quota_a",
        "acct_ws_quota_b",
        "acct_ws_midstream_overload",
    ]
    .into_iter()
    .map(|id| {
        (
            ProviderAccountId::new(id).expect("account"),
            RuntimeAccount::new(provider.clone(), BTreeSet::new()),
        )
    })
    .collect::<BTreeMap<_, _>>();
    Arc::new(FrozenAccountScope::new(
        Arc::new(RuntimeAccountDirectory::new(accounts)),
        ClientRoutingScope::all_accounts(),
    ))
}

fn global_request_location() -> gateway_core::account::RequestLocation {
    gateway_core::account::RequestLocation {
        country: "NZ".to_owned(),
        region: "Auckland".to_owned(),
        city: "Auckland".to_owned(),
        timezone: "Pacific/Auckland".parse().expect("valid timezone"),
    }
}

#[derive(Debug)]
struct RequestRewriteMiddleware {
    rewrites: Arc<Mutex<usize>>,
    target: Map<String, Value>,
}

impl MiddlewarePlan for RequestRewriteMiddleware {
    fn handle(
        &self,
        context: MiddlewareContext,
        request: MiddlewareRequest,
        next: MiddlewareNext,
    ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
        assert_eq!(context.mount(), MiddlewareMount::Attempt);
        assert!(context.account_id().is_some());
        *self.rewrites.lock().unwrap() += 1;
        let headers = request.headers().to_vec();
        next.run(
            request
                .replace_parts(
                    "openai".into(),
                    headers,
                    Bytes::from(serde_json::to_vec(&self.target).unwrap()),
                    None,
                )
                .unwrap(),
        )
    }
}

#[derive(Debug)]
struct RecordingMiddleware {
    observed: Arc<Mutex<Vec<Map<String, Value>>>>,
    replacement: (String, Value),
    request_headers: Vec<MiddlewareHeader>,
}

impl MiddlewarePlan for RecordingMiddleware {
    fn handle(
        &self,
        context: MiddlewareContext,
        request: MiddlewareRequest,
        next: MiddlewareNext,
    ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
        assert_eq!(context.mount(), MiddlewareMount::Attempt);
        assert_eq!(request.protocol(), "openai");
        let (protocol, mut headers, bytes) = request.clone().into_parts();
        let mut body: Map<String, Value> = serde_json::from_slice(&bytes).unwrap();
        self.observed.lock().unwrap().push(body.clone());
        body.insert(self.replacement.0.clone(), self.replacement.1.clone());
        headers.extend(self.request_headers.clone());
        next.run(
            request
                .replace_parts(
                    protocol,
                    headers,
                    Bytes::from(serde_json::to_vec(&body).unwrap()),
                    None,
                )
                .unwrap(),
        )
    }
}

#[derive(Debug)]
struct TestExtensionLease;

impl ExtensionSetLease for TestExtensionLease {
    fn is_ready(&self) -> bool {
        true
    }
}

pub(super) fn context_with_middleware(
    request_id: &str,
    plan: Arc<dyn MiddlewarePlan>,
    fast_mode: FastMode,
) -> AttemptContext {
    context_with_middleware_and_profile(request_id, plan, fast_mode, None)
}

fn context_with_middleware_and_profile(
    request_id: &str,
    plan: Arc<dyn MiddlewarePlan>,
    fast_mode: FastMode,
    profile: Option<OpaqueProviderData>,
) -> AttemptContext {
    let plan = FrozenMiddlewarePlan::new(
        plan,
        ExtensionSetReference::new(
            ExtensionSetId::new(format!("thinking-{request_id}")).unwrap(),
            Arc::new(TestExtensionLease),
        ),
    );
    AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new(request_id).expect("request id"),
            ClientApiKeyId::new("key_openai_contract").expect("client key id"),
        )
        .with_request_profile(profile)
        .with_middleware(
            Some(plan),
            Arc::from([]),
            "/v1/responses".to_owned(),
            ClientTransport::HttpSse,
        )
        .with_request_location(Some(global_request_location())),
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(30),
        account_policy(),
        AccountAttemptContext::new(BTreeSet::new(), None, None).with_account_scope(Arc::new(
            contract_account_scope()
                .as_ref()
                .clone()
                .with_fast_mode_override(Some(fast_mode)),
        )),
        None,
        CancellationToken::new(),
    )
}

pub(super) fn context(request_id: &str, cancellation: CancellationToken) -> AttemptContext {
    context_with_fast_policy(request_id, cancellation, FastMode::Default)
}

fn context_with_fast_policy(
    request_id: &str,
    cancellation: CancellationToken,
    fast_mode: FastMode,
) -> AttemptContext {
    context_with_pricing(request_id, cancellation, fast_mode, Default::default())
}

fn context_with_pricing(
    request_id: &str,
    cancellation: CancellationToken,
    fast_mode: FastMode,
    pricing: gateway_core::metering::PricingOverrides,
) -> AttemptContext {
    AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new(request_id).expect("request id"),
            ClientApiKeyId::new("key_openai_contract").expect("client key id"),
        )
        .with_pricing(Arc::new(pricing))
        .with_request_location(Some(global_request_location())),
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(30),
        account_policy(),
        AccountAttemptContext::new(BTreeSet::new(), None, None).with_account_scope(Arc::new(
            contract_account_scope()
                .as_ref()
                .clone()
                .with_fast_mode_override(Some(fast_mode)),
        )),
        None,
        cancellation,
    )
}

pub(super) fn context_with_session_ttl(ttl: Duration) -> AttemptContext {
    session_binding::context_with_affinity_policy(
        "req_affinity_ttl",
        contract_account_scope(),
        account_policy().with_session_affinity_ttl(ttl),
    )
}

pub(super) fn context_for_request(
    request: RequestAttemptContext,
    cancellation: CancellationToken,
) -> AttemptContext {
    context_for_scope(request, cancellation, contract_account_scope())
}

pub(super) fn context_for_scope(
    request: RequestAttemptContext,
    cancellation: CancellationToken,
    scope: Arc<FrozenAccountScope>,
) -> AttemptContext {
    AttemptContext::new(
        request,
        NonZeroU32::new(1).expect("attempt"),
        SystemTime::now() + Duration::from_secs(30),
        account_policy(),
        AccountAttemptContext::new(BTreeSet::<ProviderAccountId>::new(), None, None)
            .with_account_scope(scope),
        None,
        cancellation,
    )
}

fn fallback_transport_context(request_id: &str) -> AttemptContext {
    context(request_id, CancellationToken::new()).with_transport(AttemptTransport::Fallback)
}

fn diagnostic_context(request_id: &str, account_id: &str) -> AttemptContext {
    probe_context(
        request_id,
        AccountProbeTarget::ConnectionTest(ProviderAccountId::new(account_id).unwrap()),
    )
}

fn request_with_peer_route(request_id: &str) -> RequestAttemptContext {
    RequestAttemptContext::new(
        ModelRequestId::new(request_id).unwrap(),
        ClientApiKeyId::new("key_openai_contract").unwrap(),
    )
    .with_request_location(Some(global_request_location()))
    .with_extension_scope(
        gateway_core::engine::extensions::ExtensionCallScope::default()
            .with_peer_route("0123456789abcdef0123456789abcdef".parse().unwrap()),
    )
}

fn probe_context(request_id: &str, target: AccountProbeTarget) -> AttemptContext {
    AttemptContext::new(
        request_with_peer_route(request_id),
        NonZeroU32::new(1).expect("attempt"),
        SystemTime::now() + Duration::from_secs(30),
        account_policy(),
        AccountAttemptContext::diagnostic(BTreeSet::new(), target, None),
        None,
        CancellationToken::new(),
    )
}

fn context_with_state_owner(request_id: &str, owner_account_id: &str) -> AttemptContext {
    context_with_state_owner_and_location(
        request_id,
        owner_account_id,
        Some(global_request_location()),
    )
}

fn context_with_state_owner_and_location(
    request_id: &str,
    owner_account_id: &str,
    location: Option<gateway_core::account::RequestLocation>,
) -> AttemptContext {
    context_with_request_settings(
        request_id,
        owner_account_id,
        location,
        None,
        Default::default(),
    )
}

fn context_with_request_settings(
    request_id: &str,
    owner_account_id: &str,
    location: Option<gateway_core::account::RequestLocation>,
    profile: Option<OpaqueProviderData>,
    country: OpenAiRequestCountry,
) -> AttemptContext {
    let owner = ProviderAccountStateOwner::new(
        ProviderKind::new("openai").expect("provider"),
        ProviderAccountId::new(owner_account_id).expect("owner account id"),
    );
    AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new(request_id).expect("request id"),
            ClientApiKeyId::new("key_openai_contract").expect("client key id"),
        )
        .with_request_location(location)
        .with_openai_request_settings(gateway_core::settings::OpenAiRequestSettings {
            request_country: country,
            ..Default::default()
        })
        .with_request_profile(profile),
        NonZeroU32::new(1).expect("attempt"),
        SystemTime::now() + Duration::from_secs(30),
        account_policy(),
        AccountAttemptContext::new(BTreeSet::new(), None, Some(owner))
            .with_account_scope(contract_account_scope()),
        None,
        CancellationToken::new(),
    )
}

fn replay_any_context(request_id: &str, owner_account_id: &str) -> AttemptContext {
    let owner_account = ProviderAccountId::new(owner_account_id).expect("owner account id");
    let provider = ProviderKind::new("openai").expect("provider");
    let owner = ProviderAccountStateOwner::new(provider.clone(), owner_account.clone());
    let continuation = NativeContinuationPin::new(
        PreviousResponseId::new("client-previous-response"),
        PreviousResponseId::new("upstream-previous-response"),
        ClientApiKeyId::new("key_openai_contract").expect("client key id"),
        provider,
        owner_account,
    );
    AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new(request_id).expect("request id"),
            ClientApiKeyId::new("key_openai_contract").expect("client key id"),
        )
        .with_request_location(Some(global_request_location())),
        NonZeroU32::new(2).expect("attempt"),
        SystemTime::now() + Duration::from_secs(30),
        account_policy(),
        AccountAttemptContext::new(BTreeSet::new(), None, Some(owner))
            .with_account_scope(contract_account_scope()),
        Some(ContinuationBinding::Pinned(continuation)),
        CancellationToken::new(),
    )
    .with_continuation_attempt(ContinuationAttempt::ReplayAny)
}

fn pinned_continuation_context(
    request_id: &str,
    account_id: &str,
    client_previous_response_id: &str,
    upstream_previous_response_id: &str,
    attempt_index: u32,
    continuation_attempt: ContinuationAttempt,
) -> AttemptContext {
    let account = ProviderAccountId::new(account_id).expect("account id");
    let provider = ProviderKind::new("openai").expect("provider");
    let owner = ProviderAccountStateOwner::new(provider.clone(), account.clone());
    let continuation = NativeContinuationPin::new(
        PreviousResponseId::new(client_previous_response_id),
        PreviousResponseId::new(upstream_previous_response_id),
        ClientApiKeyId::new("key_openai_contract").expect("client key id"),
        provider,
        account,
    );
    AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new(request_id).expect("request id"),
            ClientApiKeyId::new("key_openai_contract").expect("client key id"),
        )
        .with_request_location(Some(global_request_location())),
        NonZeroU32::new(attempt_index).expect("attempt index"),
        SystemTime::now() + Duration::from_secs(30),
        account_policy(),
        AccountAttemptContext::new(BTreeSet::new(), None, Some(owner))
            .with_account_scope(contract_account_scope()),
        Some(ContinuationBinding::Pinned(continuation)),
        CancellationToken::new(),
    )
    .with_continuation_attempt(continuation_attempt)
}

fn external_continuation_context(request_id: &str) -> AttemptContext {
    AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new(request_id).expect("request id"),
            ClientApiKeyId::new("key_openai_contract").expect("client key id"),
        )
        .with_request_location(Some(global_request_location())),
        NonZeroU32::new(1).expect("attempt"),
        SystemTime::now() + Duration::from_secs(30),
        account_policy(),
        AccountAttemptContext::new(BTreeSet::new(), None, None)
            .with_account_scope(contract_account_scope()),
        Some(ContinuationBinding::External(PreviousResponseId::new(
            "external-previous-response",
        ))),
        CancellationToken::new(),
    )
}

async fn capture_scoped_http_request(
    request_id: &str,
    selected_account_id: &str,
    owner_account_id: &str,
    body: Map<String, serde_json::Value>,
    mut protocol_context: Map<String, serde_json::Value>,
) -> wiremock::Request {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, selected_account_id).await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(CAPTURE_COMPLETED_SSE),
        )
        .expect(1)
        .mount(&server)
        .await;
    protocol_context.insert("use_websocket".to_owned(), json!(false));
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", body)
            .expect("OpenAI payload")
            .with_context(protocol_context),
    ));
    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", operation),
            context_with_state_owner(request_id, owner_account_id),
        )
        .await
        .expect("prepare scoped provider stream");
    while let Some(event) = stream.next().await {
        event.expect("scoped provider response");
    }
    let mut requests = server
        .received_requests()
        .await
        .expect("captured scoped request");
    assert_eq!(requests.len(), 1);
    requests.pop().expect("single scoped request")
}

#[tokio::test]
async fn provider_should_send_the_request_snapshot_location_to_the_upstream() {
    let body = json!({
        "model": "gpt-5.4",
        "input": [{
            "role": "user",
            "content": [{"type": "input_text", "text": "<environment_context><current_date>2026-10-22</current_date><timezone>UTC</timezone></environment_context>"}],
            "internal_chat_message_metadata_passthrough": {
                "content_item_kinds": ["environments.environment_context"],
                "create_time": 1789293131.822
            }
        }],
        "tools": [{"type": "web_search"}]
    }).as_object().expect("request object").clone();
    let captured = capture_scoped_http_request(
        "req_configured_location",
        "acct_provider_contract",
        "acct_provider_contract",
        body,
        Map::new(),
    )
    .await;
    let body = captured_request_body(&captured);
    assert_eq!(
        body.pointer("/tools/0/user_location"),
        Some(&json!({
            "type": "approximate", "country": "NZ", "region": "Auckland", "city": "Auckland", "timezone": "Pacific/Auckland"
        }))
    );
    assert_eq!(
        body.pointer("/input/0/content/0/text"),
        Some(&json!(
            "<environment_context><current_date>2026-10-22</current_date><timezone>Pacific/Auckland</timezone></environment_context>"
        ))
    );
    assert_eq!(
        body.pointer("/input/0/internal_chat_message_metadata_passthrough/create_time"),
        Some(&json!(1789293131.822))
    );
}

#[tokio::test]
async fn provider_should_override_unclassified_time_contexts_over_websocket() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let base_url = format!("http://{}", listener.local_addr().expect("address"));
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.expect("accept websocket");
        let mut socket = accept_codex_test_websocket(socket).await;
        let message = socket.next().await.expect("request").expect("valid frame");
        let body: Value = serde_json::from_str(message.to_text().expect("text")).expect("JSON");
        socket.send(Message::Text(json!({
            "type": "response.completed",
            "response": {"id": "resp_location", "model": "gpt-5.4", "status": "completed", "output": []}
        }).to_string().into())).await.expect("complete response");
        body
    });
    let environment = "<environment_context><cwd>/home/example/项目</cwd><current_date>2026-10-22</current_date><timezone>Asia/Shanghai</timezone></environment_context>";
    let desktop = "<codex_apps_client_time_context><timezone>Asia/Shanghai</timezone><current_date>2026-10-21</current_date></codex_apps_client_time_context>";
    let payload = ProtocolPayload::json_object(
        "openai",
        json!({
            "model": "gpt-5.4",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": environment}]},
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": desktop}]}
            ],
            "tools": [{"type": "web_search"}]
        }).as_object().expect("request object").clone(),
    )
    .expect("payload")
    .with_context(Map::from_iter([("use_websocket".to_owned(), json!(true))]));
    let mut stream = provider_with_base_url(&store, base_url)
        .execute(
            planned_request(
                "openai",
                Operation::Generate(GenerateRequest::from_protocol_payload(payload)),
            ),
            context_with_state_owner("req_ws_location", "acct_provider_contract"),
        )
        .await
        .expect("provider stream");
    while let Some(event) = stream.next().await {
        event.expect("successful websocket response");
    }
    let body = server.await.expect("server");
    assert_eq!(
        body.pointer("/input/1/content/0/text"),
        Some(&json!(desktop.replace("Asia/Shanghai", "Pacific/Auckland")))
    );
    assert_eq!(body.get("request_country"), Some(&Value::Null));
    assert_eq!(
        body.pointer("/input/0/content/0/text"),
        Some(&json!(
            environment.replace("Asia/Shanghai", "Pacific/Auckland")
        ))
    );
    assert_eq!(
        body.pointer("/tools/0/user_location/timezone"),
        Some(&json!("Pacific/Auckland"))
    );
    assert!(
        body.pointer("/input/0/internal_chat_message_metadata_passthrough")
            .is_none()
    );
}

async fn capture_turn_state_request(
    current_turn_id: Option<&str>,
    client_turn_state: Option<&str>,
) -> wiremock::Request {
    let account_id = "acct_session_affinity";
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, account_id).await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(CAPTURE_COMPLETED_SSE),
        )
        .expect(1)
        .mount(&server)
        .await;
    let session_state = Map::from_iter([
        ("account_id".to_owned(), json!(account_id)),
        ("conversation_id".to_owned(), json!("conversation")),
        ("turn_state".to_owned(), json!("previous-turn-state")),
        ("client_turn_id".to_owned(), json!("turn-same")),
        ("continuation_scope".to_owned(), json!("persisted")),
    ]);
    let mut protocol_context = Map::from_iter([("use_websocket".to_owned(), json!(false))]);
    if let Some(current_turn_id) = current_turn_id {
        protocol_context.insert(
            "turn_metadata".to_owned(),
            Value::String(json!({"turn_id": current_turn_id}).to_string()),
        );
    }
    if let Some(client_turn_state) = client_turn_state {
        protocol_context.insert("turn_state".to_owned(), json!(client_turn_state));
        protocol_context.insert(
            "opaque_request_headers".to_owned(),
            json!([["x-codex-turn-state", STANDARD.encode(client_turn_state)]]),
        );
    }
    let mut body = Map::from_iter([
        ("model".to_owned(), json!("gpt-5.4")),
        ("input".to_owned(), json!("current input")),
        ("previous_response_id".to_owned(), json!("resp_previous")),
        ("client_metadata".to_owned(), json!({"custom":"preserved"})),
    ]);
    if let Some(state) = client_turn_state {
        for key in ["turnState", "turn_state", "x-codex-turn-state"] {
            body.insert(key.to_owned(), json!(state));
            body["client_metadata"]
                .as_object_mut()
                .unwrap()
                .insert(key.to_owned(), json!(state));
        }
    }
    let operation = Operation::Generate(
        GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("openai", body)
                .expect("OpenAI payload")
                .with_context(protocol_context),
        )
        .with_provider_session_state(
            ProviderSessionState::new("openai", session_state).expect("provider session state"),
        ),
    );
    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", operation),
            context("req_client_turn_state", CancellationToken::new()),
        )
        .await
        .expect("prepare turn-state provider stream");
    while let Some(event) = stream.next().await {
        event.expect("turn-state provider response");
    }
    let mut requests = server
        .received_requests()
        .await
        .expect("captured turn-state request");
    assert_eq!(requests.len(), 1);
    requests.pop().expect("single turn-state request")
}

fn captured_header_values(request: &wiremock::Request, name: &str) -> Vec<Vec<u8>> {
    request
        .headers
        .get_all(name)
        .iter()
        .map(|value| value.as_bytes().to_vec())
        .collect()
}

fn captured_request_body(request: &wiremock::Request) -> serde_json::Value {
    let body = if request
        .headers
        .get("content-encoding")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("zstd"))
    {
        zstd::stream::decode_all(std::io::Cursor::<&[u8]>::new(request.body.as_ref()))
            .expect("zstd body should decode")
    } else {
        request.body.to_vec()
    };
    serde_json::from_slice(&body).expect("captured JSON body")
}

async fn paused_chunked_sse_server(
    first_chunk: String,
    second_chunk: String,
) -> (
    String,
    oneshot::Sender<()>,
    oneshot::Receiver<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind chunked SSE listener");
    let base_url = format!(
        "http://{}",
        listener.local_addr().expect("listener address")
    );
    let (release_sender, release_receiver) = oneshot::channel();
    let (first_chunk_sender, first_chunk_sent) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept chunked SSE request");
        // 读完正文再正常结束 SSE，避免关闭时因未读请求数据触发连接重置
        crate::transport::read_http_request_with_body(&mut stream).await;
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
            )
            .await
            .expect("write chunked SSE headers");
        write_http_chunk(&mut stream, &first_chunk).await;
        let _ = first_chunk_sender.send(());
        let _ = release_receiver.await;
        if !second_chunk.is_empty() {
            write_http_chunk(&mut stream, &second_chunk).await;
        }
        stream
            .write_all(b"0\r\n\r\n")
            .await
            .expect("terminate chunked SSE response");
    });
    (base_url, release_sender, first_chunk_sent, server)
}

async fn truncated_chunked_sse_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind truncated SSE listener");
    let base_url = format!(
        "http://{}",
        listener.local_addr().expect("listener address")
    );
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept SSE request");
        read_http_request(&mut stream).await;
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n20\r\npartial",
            )
            .await
            .expect("write truncated chunked response");
        stream.flush().await.expect("flush truncated response");
    });
    (base_url, server)
}

async fn capture_http_request(stream: &mut TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    loop {
        let read = stream.read(&mut buffer).await.expect("read HTTP request");
        if read == 0 {
            return request;
        }
        request.extend_from_slice(&buffer[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            return request;
        }
    }
}

async fn read_http_request(stream: &mut TcpStream) {
    drop(capture_http_request(stream).await);
}

async fn write_http_chunk(stream: &mut TcpStream, body: &str) {
    write_http_chunk_bytes(stream, body.as_bytes()).await;
}

async fn write_http_chunk_bytes(stream: &mut TcpStream, body: &[u8]) {
    stream
        .write_all(format!("{:X}\r\n", body.len()).as_bytes())
        .await
        .expect("write HTTP chunk size");
    stream.write_all(body).await.expect("write HTTP chunk body");
    stream
        .write_all(b"\r\n")
        .await
        .expect("terminate HTTP chunk");
    stream.flush().await.expect("flush HTTP chunk");
}

#[tokio::test]
async fn openai_provider_rejects_a_foreign_provider_candidate_before_account_selection() {
    let store = Arc::new(MemoryAccountStore::default());
    let result = provider(&store)
        .execute(
            planned_request("xai", generate_operation()),
            context("req_foreign_provider", CancellationToken::new()),
        )
        .await;
    let Err(error) = result else {
        panic!("foreign provider candidate must fail")
    };

    assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
}

#[tokio::test]
async fn cancelled_attempt_fails_before_account_selection_or_upstream_send() {
    let store = Arc::new(MemoryAccountStore::default());
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let result = provider(&store)
        .execute(
            planned_request("openai", generate_operation()),
            context("req_cancelled", cancellation),
        )
        .await;
    let Err(error) = result else {
        panic!("cancelled attempt must fail")
    };

    assert_eq!(error.kind(), ProviderErrorKind::Cancelled);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
}

#[tokio::test]
async fn truncated_http_stream_allows_account_rotation_only_before_client_delivery() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_truncated_stream").await;
    let (base_url, server) = truncated_chunked_sse_server().await;
    let mut stream = provider_with_base_url(&store, base_url)
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_truncated_stream", CancellationToken::new()),
        )
        .await
        .expect("prepare HTTP stream");

    let error = loop {
        match stream.next().await {
            Some(Ok(_)) => {}
            Some(Err(error)) => break error,
            None => panic!("truncated response must surface a transport error"),
        }
    };
    server.await.expect("truncated SSE server");

    assert_eq!(error.kind(), ProviderErrorKind::Transport);
    assert_eq!(error.send_state(), UpstreamSendState::Sent);
    assert_eq!(
        error.diagnostic().and_then(|diagnostic| diagnostic.code()),
        Some("unexpected_eof")
    );
    assert!(!error.diagnostic().unwrap().as_str().contains("127.0.0.1"));
    assert!(error.allows_pre_delivery_retry());
    assert!(!error.replay_is_safe());
}

#[tokio::test]
async fn openai_provider_keeps_a_compaction_trigger_as_a_regular_generate_request() {
    let store = Arc::new(MemoryAccountStore::default());
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                (
                    "input".to_owned(),
                    json!([
                        {"type": "message", "role": "user", "content": "hello"},
                        {"type": "compaction_trigger"}
                    ]),
                ),
            ]),
        )
        .expect("OpenAI payload"),
    ));
    let result = provider(&store)
        .execute(
            planned_request("openai", operation),
            context("req_compaction", CancellationToken::new()),
        )
        .await;
    let Err(error) = result else {
        panic!("missing OpenAI account must fail")
    };

    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
}

#[tokio::test]
async fn generate_without_an_eligible_openai_account_fails_before_network_io() {
    let store = Arc::new(MemoryAccountStore::default());
    let result = provider(&store)
        .execute(
            planned_request("openai", generate_operation()),
            context("req_no_account", CancellationToken::new()),
        )
        .await;
    let Err(error) = result else {
        panic!("missing OpenAI account must fail")
    };

    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
}

#[tokio::test]
async fn quota_snapshot_race_reloads_and_sends_the_request_once() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let original = store.account("acct_provider_contract").expect("account");
    let observed_at = SystemTime::now();
    store
        .apply_quota_access(QuotaAccessChange {
            account_id: original.id().clone(),
            expected_revision: original.revision(),
            state: QuotaState::allowed(observed_at),
        })
        .await
        .expect("initial quota");
    store.on_credential_load(Arc::new(move |store, id, count| {
        Box::pin(async move {
            if count == 1 {
                let account = store.account(id.as_str()).expect("account");
                store
                    .apply_quota_access(QuotaAccessChange {
                        account_id: id.clone(),
                        expected_revision: account.revision(),
                        state: QuotaState::allowed(observed_at + Duration::from_millis(1)),
                    })
                    .await?;
            }
            Ok(())
        })
    }));
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .and(header("authorization", "Bearer at-acct_provider_contract"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(CAPTURE_COMPLETED_SSE, "text/event-stream"),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    let leases = Arc::new(TestLeaseCoordinator::default());
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::new(MemorySessionAffinity::default()),
        upstream.uri(),
        Arc::clone(&leases),
    );
    let mut stream = provider
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_quota_snapshot_race", CancellationToken::new()),
        )
        .await
        .expect("concurrent quota observation must not fail prepare");
    assert_eq!(stream.metadata().provider_account_id(), original.id());
    assert_eq!(
        store.credential_loads(),
        1,
        "observation-only quota updates must not restart selection"
    );
    assert_eq!(leases.requests.lock().expect("leases").len(), 1);
    let mut completed = false;
    while let Some(event) = stream.next().await {
        let event = event.expect("upstream event");
        completed |= event
            .wire_event()
            .is_some_and(|wire| wire.data()["type"] == "response.completed");
    }
    assert!(
        completed,
        "the successful upstream response must reach the client stream"
    );
    upstream.verify().await;
}

#[tokio::test]
async fn snapshot_retry_rechecks_account_availability_without_sending() {
    for change in ["disabled", "revoked", "exhausted"] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_provider_contract").await;
        store.on_credential_load(Arc::new(move |store, id, count| {
            Box::pin(async move {
                assert_eq!(count, 1, "an unavailable account cannot be selected again");
                let account = store.account(id.as_str()).expect("account");
                match change {
                    "disabled" => store.set_enabled(id, false).await?,
                    "revoked" => {
                        store
                            .apply_state_change(gateway_core::account::AccountStateChange {
                                account_id: id.clone(),
                                expected_revision: account.revision(),
                                credential_state: CredentialState::Invalid,
                                observed_at: SystemTime::now(),
                                error_reason: None,
                                message: None,
                            })
                            .await?
                    }
                    "exhausted" => {
                        store
                            .apply_quota_access(QuotaAccessChange {
                                account_id: id.clone(),
                                expected_revision: account.revision(),
                                state: QuotaState::exhausted(
                                    QuotaEvidence::UsageLimitReached,
                                    SystemTime::now(),
                                    None,
                                ),
                            })
                            .await?;
                    }
                    _ => unreachable!("test case"),
                }
                Ok(())
            })
        }));
        let upstream = MockServer::start().await;
        let leases = Arc::new(TestLeaseCoordinator::default());
        let provider = provider_with_affinity_and_base_url_and_leases(
            &store,
            Arc::new(MemorySessionAffinity::default()),
            upstream.uri(),
            Arc::clone(&leases),
        );
        let Err(error) = provider
            .execute(
                planned_request("openai", http_generate_operation()),
                context("req_snapshot_unavailable", CancellationToken::new()),
            )
            .await
        else {
            panic!("{change} account must not produce an upstream stream");
        };
        let expected = if change == "exhausted" {
            ProviderErrorKind::AccountPoolQuotaExhausted
        } else {
            ProviderErrorKind::NoEligibleAccount
        };
        assert_eq!(error.kind(), expected, "{change}");
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert!(leases.requests.lock().expect("leases").is_empty());
        assert!(
            upstream
                .received_requests()
                .await
                .expect("requests")
                .is_empty()
        );
    }
}

#[tokio::test]
async fn snapshot_retry_cannot_switch_a_disabled_native_continuation_account() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    create_account(&store, "acct_scope_new").await;
    store.on_credential_load(Arc::new(|store, id, count| {
        Box::pin(async move {
            assert_eq!(id.as_str(), "acct_provider_contract");
            assert_eq!(count, 1);
            store.set_enabled(id, false).await
        })
    }));
    let upstream = MockServer::start().await;
    let leases = Arc::new(TestLeaseCoordinator::default());
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::new(MemorySessionAffinity::default()),
        upstream.uri(),
        Arc::clone(&leases),
    );
    let Err(error) = provider
        .execute(
            planned_request("openai", http_generate_operation()),
            pinned_continuation_context(
                "req_snapshot_pinned",
                "acct_provider_contract",
                "client-previous",
                "upstream-previous",
                1,
                ContinuationAttempt::Native,
            ),
        )
        .await
    else {
        panic!("native continuation cannot move to the healthy second account");
    };
    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert!(leases.requests.lock().expect("leases").is_empty());
    assert!(
        upstream
            .received_requests()
            .await
            .expect("requests")
            .is_empty()
    );
}

#[tokio::test]
async fn repeated_snapshot_conflicts_are_bounded_and_report_the_selection_stage() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    store.on_credential_load(Arc::new(|store, id, count| {
        Box::pin(async move {
            assert!(count <= 4, "snapshot conflict retries must be bounded");
            bump_account_weight(store, id, count);
            Ok(())
        })
    }));
    let upstream = MockServer::start().await;
    let leases = Arc::new(TestLeaseCoordinator::default());
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::new(MemorySessionAffinity::default()),
        upstream.uri(),
        Arc::clone(&leases),
    );
    let Err(error) = provider
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_snapshot_conflicts", CancellationToken::new()),
        )
        .await
    else {
        panic!("continuously changing snapshots must not be sent");
    };
    assert_eq!(
        error.kind(),
        ProviderErrorKind::ProviderInfrastructureUnavailable
    );
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    let diagnostic = error.diagnostic().expect("selection diagnostic");
    assert_eq!(diagnostic.stage(), Some("account_selection"));
    assert_eq!(diagnostic.code(), Some("account_snapshot_conflict"));
    assert_eq!(store.credential_loads(), 4);
    assert!(leases.requests.lock().expect("leases").is_empty());
    assert!(
        upstream
            .received_requests()
            .await
            .expect("requests")
            .is_empty()
    );
}

#[tokio::test]
async fn api_websocket_precheck_and_selection_share_the_snapshot_retry_budget() {
    let upstream = MockServer::start().await;
    let store = Arc::new(MemoryAccountStore::default());
    store
        .seed_api_key(
            "acct_provider_contract",
            upstream.uri(),
            provider_openai::credential::ResponsesTransport::PreferWebsocket,
        )
        .await;
    store.on_credential_load(Arc::new(|store, id, count| {
        Box::pin(async move {
            assert!(
                count <= 6,
                "both credential checks must share one retry budget"
            );
            // 第 1、4 次在传输预检冲突，第 3、6 次在最终候选校验冲突
            if matches!(count, 1 | 3 | 4 | 6) {
                bump_account_weight(store, id, count);
            }
            Ok(())
        })
    }));
    let leases = Arc::new(TestLeaseCoordinator::default());
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::new(MemorySessionAffinity::default()),
        upstream.uri(),
        Arc::clone(&leases),
    );
    let warmup = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            json!({"model":"gpt-5.4","input":[],"store":false,"generate":false})
                .as_object()
                .expect("object")
                .clone(),
        )
        .expect("warmup"),
    ));
    let Err(error) = provider
        .execute(
            planned_request("openai", warmup),
            context("req_api_snapshot_conflicts", CancellationToken::new()),
        )
        .await
    else {
        panic!("mixed snapshot conflicts must stop before WebSocket connection");
    };
    assert_eq!(
        error.kind(),
        ProviderErrorKind::ProviderInfrastructureUnavailable
    );
    assert_eq!(
        error.diagnostic().and_then(|diagnostic| diagnostic.code()),
        Some("account_snapshot_conflict")
    );
    assert_eq!(store.credential_loads(), 6);
    assert!(leases.requests.lock().expect("leases").is_empty());
    assert!(
        upstream
            .received_requests()
            .await
            .expect("requests")
            .is_empty()
    );
}

// 调度权重属于选号事实，每次变化都必须让已选快照失效
fn bump_account_weight(store: &MemoryAccountStore, id: &ProviderAccountId, count: usize) {
    store.set_scheduling(
        id.as_str(),
        None,
        AccountWeight::new(u16::try_from(count + 1).expect("small count")).expect("weight"),
    );
}

async fn exhaust_account_quota(store: &Arc<MemoryAccountStore>, account_id: &str) {
    let account = store.account(account_id).expect("test account");
    store
        .apply_quota_access(QuotaAccessChange {
            account_id: account.id().clone(),
            expected_revision: account.revision(),
            state: QuotaState::exhausted(QuotaEvidence::UsageLimitReached, SystemTime::now(), None),
        })
        .await
        .expect("exhaust account quota");
}

#[tokio::test]
async fn exhausted_account_pool_returns_usage_limit_before_http_or_websocket_network_io() {
    let store = Arc::new(MemoryAccountStore::default());
    for id in ["acct_provider_contract", "acct_scope_new"] {
        create_account(&store, id).await;
        exhaust_account_quota(&store, id).await;
    }
    // 范围外的可用账号不能掩盖当前 Client Key 的额度耗尽
    create_account(&store, "acct_outside_scope").await;
    let server = MockServer::start().await;
    let provider = provider_with_base_url(&store, server.uri());
    for operation in [http_generate_operation(), generate_operation()] {
        let Err(error) = Arc::clone(&provider)
            .execute(
                planned_request("openai", operation),
                context("req_exhausted_pool", CancellationToken::new()),
            )
            .await
        else {
            panic!("exhausted pool must fail before opening an upstream stream");
        };
        assert_eq!(error.kind(), ProviderErrorKind::AccountPoolQuotaExhausted);
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert_eq!(error.upstream_status(), None);
        let gateway = gateway_core::error::GatewayError::from_provider(&error);
        assert_eq!(gateway.kind().as_str(), "account_pool_quota_exhausted");
        assert_eq!(gateway.quota_reset_at(), None);
        assert_eq!(gateway.retry_after(), None);
        assert_eq!(
            gateway.diagnostic().map(|diagnostic| diagnostic.as_str()),
            Some("网关可选账号的额度均已用完")
        );
        assert!(error.client_visible_upstream_error().is_none());
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn exhausted_account_pool_does_not_mask_a_remaining_healthy_account() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    exhaust_account_quota(&store, "acct_provider_contract").await;
    create_account(&store, "acct_scope_new").await;
    let server = MockServer::start().await;
    let stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_partial_exhaustion", CancellationToken::new()),
        )
        .await
        .expect("remaining account is selected");
    assert_eq!(
        stream.metadata().provider_account_id().as_str(),
        "acct_scope_new"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn exhausted_account_pool_classification_preserves_other_unavailability_causes() {
    for enabled in [true, false] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account_with_enabled(&store, "acct_provider_contract", enabled).await;
        exhaust_account_quota(&store, "acct_provider_contract").await;
        if enabled {
            create_account(&store, "acct_scope_new").await;
            let account = store.account("acct_scope_new").expect("test account");
            store
                .apply_state_change(gateway_core::account::AccountStateChange {
                    account_id: account.id().clone(),
                    expected_revision: account.revision(),
                    credential_state: CredentialState::Expired,
                    observed_at: SystemTime::now(),
                    error_reason: None,
                    message: None,
                })
                .await
                .expect("expire other account");
        }
        let Err(error) = provider(&store)
            .execute(
                planned_request("openai", http_generate_operation()),
                context("req_mixed_unavailability", CancellationToken::new()),
            )
            .await
        else {
            panic!("unavailable accounts cannot execute");
        };
        assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    }
}

#[tokio::test]
async fn exhausted_pinned_account_keeps_quota_cause_for_native_continuation_recovery() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    exhaust_account_quota(&store, "acct_provider_contract").await;
    create_account(&store, "acct_scope_new").await;
    let Err(error) = provider(&store)
        .execute(
            planned_request("openai", http_generate_operation()),
            pinned_continuation_context(
                "req_exhausted_pin",
                "acct_provider_contract",
                "client-previous",
                "upstream-previous",
                1,
                ContinuationAttempt::Native,
            ),
        )
        .await
    else {
        panic!("native continuation cannot use the other account before recovery");
    };
    assert_eq!(error.kind(), ProviderErrorKind::AccountPoolQuotaExhausted);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
}

#[tokio::test]
async fn image_endpoints_bypass_only_the_text_catalog_and_preserve_the_current_codex_wire() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            br#"{"models":[{"slug":"gpt-5.4","display_name":"GPT-5.4","supported_in_api":true}]}"#,
            "application/json",
        ))
        .expect(1)
        .mount(&server)
        .await;

    let cases = [
        (
            ImageRequestKind::Generation,
            "/codex/images/generations",
            br#"{ "model":"gpt-image-future", "prompt":"a lighthouse", "background":"transparent", "future_option":{"schema":2}, "future_integer":9007199254740993 }"#.as_slice(),
            br#"{ "created": 1787212800, "data": [{"b64_json":"AAEC"}], "future": 9007199254740993 }"#.as_slice(),
        ),
        (
            ImageRequestKind::Edit,
            "/codex/images/edits",
            br#"{"model":"gpt-image-2","images":[{"image_url":"data:image/png;base64,AAEC"}],"prompt":"add fog","prompt":"duplicate remains opaque"}"#.as_slice(),
            br#"{"created":1787212801,"data":[{"b64_json":"AwQF"}],"quality":"high"}"#.as_slice(),
        ),
        (
            ImageRequestKind::Generation,
            "/codex/images/generations",
            br#"{"model":"gpt-image-2.5-flare","prompt":"a lighthouse","quality":"xhigh"}"#.as_slice(),
            br#"{"created":1788900000,"data":[{"b64_json":"AAEC"}],"quality":"xhigh"}"#.as_slice(),
        ),
        (
            ImageRequestKind::Edit,
            "/codex/images/edits",
            br#"{"model":"gpt-image-2.5-sunburst","images":[{"image_url":"data:image/png;base64,AAEC"}],"prompt":"add fog","quality":"max"}"#.as_slice(),
            br#"{"created":1788900001,"data":[{"b64_json":"AwQF"}],"quality":"max"}"#.as_slice(),
        ),
    ];
    for (_, endpoint, body, response_body) in &cases {
        Mock::given(method("POST"))
            .and(path(*endpoint))
            .and(header("originator", "codex_cli_rs"))
            .and(header("x-codex-image-turn-id", "turn_image_contract"))
            .and(header("version", "0.144.0"))
            .and(header("accept", "*/*"))
            .and(body_bytes(body.to_vec()))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .insert_header("x-request-id", "upstream_image_request")
                    .insert_header("x-future-image-header", "preserved")
                    .set_body_raw(response_body.to_vec(), "application/json"),
            )
            .expect(1)
            .mount(&server)
            .await;
    }

    let provider = provider_with_catalog_and_base_url(&store, server.uri()).await;
    let catalog = provider
        .query_model_capabilities()
        .await
        .expect("text model catalog");
    assert!(
        catalog
            .iter()
            .all(|model| model.upstream_model().as_str() != "gpt-image-2"),
        "the image model must not be published as a text model"
    );

    for (index, (kind, _, body, expected_response)) in cases.iter().enumerate() {
        let payload = RawJsonPayload::new("openai", Bytes::copy_from_slice(body))
            .expect("image payload")
            .with_context(Map::from_iter([(
                "image_turn_id".to_owned(),
                json!("turn_image_contract"),
            )]));
        let operation = Operation::GenerateImage(ImageRequest::from_raw_json(*kind, payload));
        let request = planned_provider_endpoint_request("openai", operation);
        let mut stream = Arc::clone(&provider)
            .execute(
                request,
                context(
                    &format!("req_image_contract_{index}"),
                    CancellationToken::new(),
                ),
            )
            .await
            .expect("prepare image provider stream");
        let mut raw_response = None;
        let mut completed = false;
        let mut observed_http_json = false;
        while let Some(event) = stream.next().await {
            let event = event.expect("image provider event");
            assert!(
                event
                    .canonical_facts()
                    .iter()
                    .all(|fact| !matches!(fact, GatewayEvent::Usage(_))),
                "missing upstream usage must remain unknown"
            );
            completed |= event
                .canonical_facts()
                .iter()
                .any(|event| matches!(event, GatewayEvent::Completed(_)));
            if let Some(raw) = event.wire_event().and_then(|wire| wire.raw_json_body()) {
                assert!(raw_response.replace(raw.clone()).is_none());
            }
            if let Some(observation) = event.response_observation() {
                observed_http_json |= observation.transport().as_str() == "http_json"
                    && observation.status_code() == Some(200)
                    && observation.client_headers().iter().any(|header| {
                        header.name() == "x-future-image-header"
                            && header.value().as_ref() == b"preserved"
                    });
            }
        }

        assert!(completed);
        assert!(observed_http_json);
        assert_eq!(raw_response.as_deref(), Some(*expected_response));
    }
    server.verify().await;
}

#[tokio::test]
async fn image_quota_headers_keep_the_codex_weekly_window_and_access_state() {
    let store = Arc::new(MemoryAccountStore::default());
    let account_id = "acct_provider_contract";
    create_account(&store, account_id).await;
    let account = store.account(account_id).expect("account");
    let server = MockServer::start().await;
    let (provider, quota) = provider_and_quota_with_affinity_and_base_url_and_leases(
        &store,
        Arc::new(MemorySessionAffinity::default()),
        server.uri(),
        Arc::new(TestLeaseCoordinator::default()),
        0,
    );
    let core_headers = [
        ("x-codex-active-limit", "codex"),
        ("x-codex-primary-used-percent", "95"),
        ("x-codex-primary-window-minutes", "10080"),
        ("x-codex-primary-reset-at", "1900604800"),
        ("x-codex-allowed", "true"),
    ]
    .map(|(name, value)| (name.to_owned(), value.to_owned()));
    quota
        .synchronize_passive_rate_limits(
            &account,
            &crate::support::quota_header_observations(&core_headers, SystemTime::now()),
        )
        .await
        .expect("initial weekly quota");
    let initial = quota.read_account(account.id()).await.unwrap().unwrap();
    let response = br#"{"data":[{"b64_json":"AAEC"}]}"#;
    // 生图响应仅用 active-limit 标明归属，窗口仍使用通用 x-codex 头
    Mock::given(method("POST"))
        .and(path("/codex/images/generations"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-codex-active-limit", "imagegen_premium")
                .insert_header("x-codex-primary-used-percent", "0")
                .insert_header("x-codex-primary-window-minutes", "1440")
                .insert_header("x-codex-primary-reset-at", "1900000000")
                .insert_header("x-codex-secondary-used-percent", "0")
                .insert_header("x-codex-secondary-window-minutes", "0")
                .insert_header("x-codex-secondary-reset-at", "")
                .set_body_raw(response.as_slice(), "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let payload = RawJsonPayload::new(
        "openai",
        Bytes::from_static(br#"{"model":"gpt-image-2.6-flare","prompt":"a tree"}"#),
    )
    .unwrap();
    let operation = Operation::GenerateImage(ImageRequest::from_raw_json(
        ImageRequestKind::Generation,
        payload,
    ));
    let mut stream = provider
        .execute(
            planned_provider_endpoint_request("openai", operation),
            context("req_image_quota", CancellationToken::new()),
        )
        .await
        .expect("image stream");
    let mut delivered = None;
    while let Some(event) = stream.next().await {
        let event = event.expect("image event");
        if let Some(body) = event.wire_event().and_then(|wire| wire.raw_json_body()) {
            delivered = Some(body.clone());
        }
    }
    assert_eq!(delivered.as_deref(), Some(response.as_slice()));

    let snapshot = quota.read_account(account.id()).await.unwrap().unwrap();
    let core = snapshot
        .windows()
        .iter()
        .find(|window| window.is_account_wide())
        .unwrap();
    let image = snapshot
        .windows()
        .iter()
        .find(|window| window.source() == "imagegen_premium")
        .unwrap();
    assert_eq!(core, &initial.windows()[0]);
    assert_eq!(image.window_seconds(), Some(86_400));
    assert_eq!(image.used_percent(), Some(0.0));
    assert!(!image.is_account_wide());
    assert_eq!(store.account(account_id).unwrap().quota(), initial.quota());

    quota
        .synchronize_passive_rate_limits(
            &account,
            &crate::support::quota_header_observations(&core_headers, SystemTime::now()),
        )
        .await
        .expect("next Codex quota observation");
    let refreshed = quota.read_account(account.id()).await.unwrap().unwrap();
    assert_eq!(refreshed.windows(), snapshot.windows());
    server.verify().await;
}

#[tokio::test]
async fn image_endpoints_should_report_usage_before_delivering_the_unchanged_body() {
    let response = br#"{ "created":1778832973,"data":[{"b64_json":"AAEC"}],"quality":"medium","size":"1024x1536","usage":{"input_tokens":1474,"input_tokens_details":{"image_tokens":1457,"text_tokens":17,"cached_tokens":100},"output_tokens":1372,"output_tokens_details":{"image_tokens":1372,"text_tokens":0},"total_tokens":2846},"future":9007199254740993 }"#;
    let expected = Usage {
        input_tokens: Some(1474),
        output_tokens: Some(1372),
        cached_input_tokens: Some(100),
        image_input_tokens: Some(1457),
        image_output_tokens: Some(1372),
        total_tokens: Some(2846),
        ..Usage::default()
    };
    for kind in [ImageRequestKind::Generation, ImageRequestKind::Edit] {
        let events = image_usage_events(kind, response).await;
        let usage = events
            .iter()
            .flat_map(|event| event.canonical_facts())
            .filter_map(|fact| match fact {
                GatewayEvent::Usage(usage) => Some(usage.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(usage.as_slice(), std::slice::from_ref(&expected));
        let usage_index = events
            .iter()
            .position(|event| {
                event
                    .canonical_facts()
                    .iter()
                    .any(|fact| matches!(fact, GatewayEvent::Usage(_)))
            })
            .expect("usage event");
        let wire_index = events
            .iter()
            .position(|event| {
                event
                    .wire_event()
                    .and_then(|wire| wire.raw_json_body())
                    .is_some()
            })
            .expect("raw image response");
        assert!(
            usage_index < wire_index,
            "usage must be observed before image delivery"
        );
        assert_eq!(
            events[wire_index]
                .wire_event()
                .and_then(|wire| wire.raw_json_body())
                .map(|body| body.as_ref()),
            Some(response.as_slice())
        );
    }
}

#[tokio::test]
async fn image_usage_should_preserve_unknown_fields_and_explicit_zero_counts() {
    let cases = [
        (json!(null), None),
        (json!({}), None),
        (json!([]), None),
        (
            json!({"input_tokens": -1, "output_tokens": "42", "total_tokens": 1.5}),
            None,
        ),
        (
            json!({"input_tokens": 0, "output_tokens": 0, "total_tokens": 0, "input_tokens_details": {"image_tokens": 0, "cached_tokens": 0}, "output_tokens_details": {"image_tokens": 0}}),
            Some(Usage {
                input_tokens: Some(0),
                output_tokens: Some(0),
                total_tokens: Some(0),
                cached_input_tokens: Some(0),
                image_input_tokens: Some(0),
                image_output_tokens: Some(0),
                ..Usage::default()
            }),
        ),
        (
            json!({"input_tokens": 17, "output_tokens": 1372, "input_tokens_details": {"image_tokens": "invalid"}, "output_tokens_details": {"image_tokens": 1372}}),
            Some(Usage {
                input_tokens: Some(17),
                output_tokens: Some(1372),
                image_output_tokens: Some(1372),
                ..Usage::default()
            }),
        ),
    ];
    for (usage, expected) in cases {
        let response = serde_json::to_vec(
            &json!({"created":1778832973,"data":[{"b64_json":"AAEC"}],"usage":usage}),
        )
        .expect("image response JSON");
        let events = image_usage_events(ImageRequestKind::Generation, &response).await;
        let actual = events
            .iter()
            .flat_map(|event| event.canonical_facts())
            .filter_map(|fact| match fact {
                GatewayEvent::Usage(usage) => Some(usage.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(actual, expected.into_iter().collect::<Vec<_>>());
        let raw = events
            .iter()
            .find_map(|event| event.wire_event().and_then(|wire| wire.raw_json_body()));
        assert_eq!(raw.map(|body| body.as_ref()), Some(response.as_slice()));
    }
}

#[tokio::test]
async fn image_prices_should_use_modality_rates_and_precede_delivery() {
    // 首个用例使用 2026-09-08 核验的真实 gpt-image-2 响应
    let cases = [
        (18, 0, 229, None, 69_600_000_u128),
        (17, 1457, 1372, None, 529_010_000),
        (100, 0, 10, Some(40), 6_500_000),
        (0, 100, 10, Some(40), 8_600_000),
        (20, 80, 10, Some(100), 4_850_000),
        (0, 0, 0, Some(0), 0),
    ];
    for (text, image, output, cached, expected_ticks) in cases {
        let mut usage = json!({
            "input_tokens":text+image,
            "input_tokens_details":{"text_tokens":text,"image_tokens":image},
            "output_tokens":output,
            "output_tokens_details":{"text_tokens":0,"image_tokens":output},
            "total_tokens":text+image+output,
        });
        if let Some(cached) = cached {
            usage["input_tokens_details"]["cached_tokens"] = json!(cached);
        }
        let response = serde_json::to_vec(&json!({"data":[{"b64_json":"AAEC"}],"usage":usage}))
            .expect("response");
        for (kind, model) in [
            (ImageRequestKind::Generation, "gpt-image-2"),
            (ImageRequestKind::Edit, "gpt-image-2-2026-04-21"),
            (ImageRequestKind::Generation, "gpt-image-2.5-sunburst"),
            (ImageRequestKind::Edit, "gpt-image-2.5-sunburst-2026-09-08"),
            (ImageRequestKind::Generation, "gpt-image-2.5-flare"),
            (ImageRequestKind::Edit, "gpt-image-2.5-flare-2026-09-08"),
            (ImageRequestKind::Generation, "gpt-image-2.6-sunburst"),
            (ImageRequestKind::Edit, "gpt-image-2.6-flare"),
        ] {
            let events = image_metering_events(kind, &response, model).await;
            let costs = events
                .iter()
                .enumerate()
                .flat_map(|(index, event)| {
                    event
                        .canonical_facts()
                        .iter()
                        .filter_map(move |fact| match fact {
                            GatewayEvent::CalculatedCost(cost) => Some((index, cost.clone())),
                            _ => None,
                        })
                })
                .collect::<Vec<_>>();
            assert_eq!(costs.len(), 1, "model={model}");
            let (cost_index, cost) = costs[0].clone();
            assert_eq!(
                cost.total().amount().scaled(),
                expected_ticks,
                "model={model}"
            );
            assert_eq!(cost.into_estimate().source().as_str(), "calculated");
            let wire_index = events
                .iter()
                .position(|event| event.wire_event().is_some())
                .expect("wire event");
            assert!(cost_index < wire_index);
            assert_eq!(
                events[wire_index]
                    .wire_event()
                    .and_then(|wire| wire.raw_json_body())
                    .map(|body| body.as_ref()),
                Some(response.as_slice())
            );
        }
    }
}

#[tokio::test]
async fn image_prices_should_remain_unknown_when_modality_or_model_is_uncertain() {
    let valid = json!({
        "input_tokens":100,
        "input_tokens_details":{"text_tokens":20,"image_tokens":80},
        "output_tokens":10,
        "output_tokens_details":{"text_tokens":0,"image_tokens":10},
        "total_tokens":110,
    });
    let mut cases = vec![
        ("gpt-image-future", valid.clone()),
        ("gpt-image-2-future", valid.clone()),
        ("gpt-image-2.5", valid.clone()),
        ("gpt-image-2.5-sunburst-future", valid.clone()),
        ("gpt-image-2.5-flare-future", valid.clone()),
        ("gpt-image-2.6", valid.clone()),
        ("gpt-image-2.6-flare-future", valid.clone()),
        ("gpt-image-2", json!(null)),
        (
            "gpt-image-2",
            json!({"input_tokens":100,"output_tokens":10}),
        ),
    ];
    for (pointer, value) in [
        ("/input_tokens", json!(101)),
        ("/input_tokens_details/text_tokens", json!(null)),
        ("/input_tokens_details/image_tokens", json!("80")),
        ("/output_tokens_details/text_tokens", json!(1)),
        ("/output_tokens_details/image_tokens", json!(9)),
        ("/output_tokens", json!(-1)),
        ("/total_tokens", json!(111)),
    ] {
        let mut usage = valid.clone();
        *usage.pointer_mut(pointer).expect("existing field") = value;
        cases.push(("gpt-image-2", usage));
    }
    for cached in [json!(40), json!(101), json!(null), json!("40")] {
        let mut usage = valid.clone();
        usage["input_tokens_details"]["cached_tokens"] = cached;
        cases.push(("gpt-image-2", usage));
    }
    cases.push(("gpt-image-2", json!({
        "input_tokens":u64::MAX,"input_tokens_details":{"text_tokens":u64::MAX,"image_tokens":0},
        "output_tokens":10,
    })));
    for (model, usage) in cases {
        let response = serde_json::to_vec(&json!({"data":[{"b64_json":"AAEC"}],"usage":usage}))
            .expect("response");
        let events = image_metering_events(ImageRequestKind::Generation, &response, model).await;
        assert!(
            events
                .iter()
                .flat_map(|event| event.canonical_facts())
                .all(|fact| !matches!(fact, GatewayEvent::CalculatedCost(_)))
        );
        assert_eq!(
            events
                .iter()
                .find_map(|event| event.wire_event().and_then(|wire| wire.raw_json_body()))
                .map(|body| body.as_ref()),
            Some(response.as_slice())
        );
    }
}

async fn image_usage_events(
    kind: ImageRequestKind,
    response: &[u8],
) -> Vec<gateway_core::event::ProviderEvent> {
    image_metering_events(kind, response, "gpt-image-2").await
}

async fn image_metering_events(
    kind: ImageRequestKind,
    response: &[u8],
    model: &str,
) -> Vec<gateway_core::event::ProviderEvent> {
    image_metering_events_with_pricing(kind, response, model, Default::default()).await
}

async fn image_metering_events_with_pricing(
    kind: ImageRequestKind,
    response: &[u8],
    model: &str,
    pricing: gateway_core::metering::PricingOverrides,
) -> Vec<gateway_core::event::ProviderEvent> {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    let endpoint = match kind {
        ImageRequestKind::Generation => "/codex/images/generations",
        ImageRequestKind::Edit => "/codex/images/edits",
    };
    Mock::given(method("POST"))
        .and(path(endpoint))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(response.to_vec(), "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let provider = provider_with_base_url(&store, server.uri());
    let payload = RawJsonPayload::new(
        "openai",
        Bytes::from(
            serde_json::to_vec(&json!({"model":model,"prompt":"draw a tree"}))
                .expect("request JSON"),
        ),
    )
    .expect("image payload");
    let operation = Operation::GenerateImage(ImageRequest::from_raw_json(kind, payload));
    let mut stream = provider
        .execute(
            planned_provider_endpoint_request("openai", operation),
            context_with_pricing(
                "req_image_usage",
                CancellationToken::new(),
                FastMode::Default,
                pricing,
            ),
        )
        .await
        .expect("prepare image stream");
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.expect("image provider event"));
    }
    server.verify().await;
    events
}

#[tokio::test]
async fn image_custom_prices_apply_text_and_image_rates_from_the_frozen_request() {
    let pricing = serde_json::from_value(json!({"openai":{"gpt-image-2":{
        "multiplierBps":20000,"bands":{
            "standard":{"input":"2","output":"0","cacheRead":"0","cacheWrite":"0"},
            "image":{"input":"8","output":"30","cacheRead":"2","cacheWrite":"0"}
        }
    }}}))
    .unwrap();
    let response = serde_json::to_vec(&json!({"data":[{"b64_json":"AAEC"}],"usage":{
        "input_tokens":100,"input_tokens_details":{"text_tokens":20,"image_tokens":80},
        "output_tokens":10,"output_tokens_details":{"text_tokens":0,"image_tokens":10},"total_tokens":110
    }})).unwrap();
    let events = image_metering_events_with_pricing(
        ImageRequestKind::Generation,
        &response,
        "gpt-image-2",
        pricing,
    )
    .await;
    let cost = events
        .iter()
        .flat_map(|event| event.canonical_facts())
        .find_map(|event| match event {
            GatewayEvent::CalculatedCost(cost) => Some(cost.clone()),
            _ => None,
        })
        .unwrap()
        .into_estimate();
    assert_eq!(cost.total().unwrap().amount().canonical(), "0.00196");
    let breakdown = cost.breakdown().unwrap();
    assert_eq!(breakdown.input_amount().amount().canonical(), "0.00008");
    assert_eq!(
        breakdown.image().unwrap().input_amount.amount().canonical(),
        "0.00128"
    );
    assert_eq!(breakdown.custom_multiplier_bps(), 20000);
}

#[tokio::test]
async fn image_endpoint_returns_the_exact_upstream_error_response() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    let request_body =
        br#"{ "model":"gpt-image-2", "images":[], "future_invalid":9007199254740993 }"#;
    let response_body = br#"{ "error":{"message":"future image validation","type":"image_error","code":"future_code"}, "future":9007199254740993 }"#;
    Mock::given(method("POST"))
        .and(path("/codex/images/edits"))
        .and(body_bytes(request_body.to_vec()))
        .respond_with(
            ResponseTemplate::new(422)
                .insert_header("content-type", "application/problem+json")
                .insert_header("x-future-image-error", "preserved")
                .set_body_bytes(response_body.to_vec()),
        )
        .expect(1)
        .mount(&server)
        .await;

    let payload =
        RawJsonPayload::new("openai", Bytes::from_static(request_body)).expect("image payload");
    let operation =
        Operation::GenerateImage(ImageRequest::from_raw_json(ImageRequestKind::Edit, payload));
    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_provider_endpoint_request("openai", operation),
            context("req_image_error", CancellationToken::new()),
        )
        .await
        .expect("prepare image provider stream");
    let error = loop {
        match stream.next().await {
            Some(Ok(_)) => {}
            Some(Err(error)) => break error,
            None => panic!("image rejection must surface an upstream response"),
        }
    };

    assert_eq!(error.upstream_status(), Some(422));
    let response = error
        .client_visible_upstream_response()
        .expect("raw upstream image error response");
    assert_eq!(response.status(), 422);
    assert_eq!(
        response.content_type(),
        Some(b"application/problem+json".as_slice())
    );
    assert_eq!(response.body().as_ref(), response_body);
    assert!(response.headers().iter().any(|header| {
        header.name() == "x-future-image-error" && header.value().as_ref() == b"preserved"
    }));
    server.verify().await;
}

#[tokio::test]
async fn search_and_images_share_responses_account_migration() {
    assert_cross_endpoint_affinity(None).await;
}

#[tokio::test]
async fn child_search_and_images_share_the_root_binding() {
    assert_cross_endpoint_affinity(Some("child-thread")).await;
}

async fn assert_cross_endpoint_affinity(thread_id: Option<&str>) {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_affinity_switch_a").await;
    create_account(&store, "acct_affinity_switch_b").await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let leases = Arc::new(TestLeaseCoordinator::default());
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/alpha/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"output":"result"})))
        .expect(2)
        .mount(&server)
        .await;
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        server.uri(),
        Arc::clone(&leases),
    );
    let root = Operation::Generate(generate_with_session_context("shared-root", None, None));
    let root_stream = Arc::clone(&provider)
        .execute(
            planned_request("openai", root.clone()),
            context("req_cross_endpoint_root", CancellationToken::new()),
        )
        .await
        .expect("root selection");
    let root_account = root_stream.metadata().provider_account_id().clone();
    drop(root_stream);
    let generation = Operation::Generate(generate_with_session_context(
        "shared-root",
        thread_id,
        None,
    ));
    let first = Arc::clone(&provider)
        .execute(
            planned_request("openai", generation.clone()),
            context("req_cross_endpoint_first", CancellationToken::new()),
        )
        .await
        .expect("first selection");
    let first_account = first.metadata().provider_account_id().clone();
    assert_eq!(
        first_account, root_account,
        "new child inherits the root account"
    );
    drop(first);
    let other_account = if first_account.as_str() == "acct_affinity_switch_a" {
        "acct_affinity_switch_b"
    } else {
        "acct_affinity_switch_a"
    };
    store.set_scheduling(
        other_account,
        None,
        AccountWeight::new(100).expect("weight"),
    );

    // 官方 Search 正文的 id 与 Responses 的 session-id 是同一个根身份
    let search = Operation::Search(StandaloneSearchRequest::from_raw_json(
        RawJsonPayload::new(
            "openai",
            Bytes::from_static(br#"{ "id":"shared-root", "commands":{}, "future":1, "future":2 }"#),
        )
        .expect("search payload")
        .with_context(thread_id.map_or_else(Map::new, |thread_id| {
            Map::from_iter([(
                "turn_metadata".to_owned(),
                json!(json!({"thread_id":thread_id}).to_string()),
            )])
        })),
    ));
    let client_key = ClientApiKeyId::new("key_openai_contract").expect("client key");
    assert_eq!(
        provider
            .request_observation(&search, &client_key)
            .continuation
            .affinity_hash,
        provider
            .request_observation(&generation, &client_key)
            .continuation
            .affinity_hash
    );
    let mut same = Arc::clone(&provider)
        .execute(
            planned_provider_endpoint_request("openai", search.clone()),
            context("req_cross_endpoint_search", CancellationToken::new()),
        )
        .await
        .expect("search selection");
    assert_eq!(
        same.metadata().provider_account_id(),
        &first_account,
        "session affinity outranks the other account's weight"
    );
    while let Some(event) = same.next().await {
        event.expect("search response");
    }
    drop(same);

    // 亲和账号的并发租约已满时，请求应切换账号
    leases
        .busy_accounts
        .lock()
        .expect("busy accounts")
        .insert(first_account.clone());
    let fallback_request = Arc::clone(&provider);
    let mut waiting = Box::pin(fallback_request.execute(
        planned_provider_endpoint_request("openai", search.clone()),
        context("req_cross_endpoint_waiting_child", CancellationToken::new()),
    ));
    if thread_id.is_some() {
        assert!(futures::FutureExt::now_or_never(waiting.as_mut()).is_none());
        drop(
            provider
                .clone()
                .execute(
                    planned_request("openai", root.clone()),
                    context(
                        "req_cross_endpoint_root_migration",
                        CancellationToken::new(),
                    ),
                )
                .await
                .unwrap(),
        );
    }
    let mut fallback = if thread_id.is_some() {
        waiting.await.unwrap()
    } else {
        Arc::clone(&provider)
            .execute(
                planned_provider_endpoint_request("openai", search),
                context("req_cross_endpoint_busy", CancellationToken::new()),
            )
            .await
            .expect("busy fallback")
    };
    assert_eq!(
        fallback.metadata().provider_account_id().as_str(),
        other_account
    );
    fallback
        .next()
        .await
        .expect("first event")
        .expect("successful JSON response");
    drop(fallback); // 只消费一个事件也必须完成绑定迁移
    leases.busy_accounts.lock().expect("busy accounts").clear();
    store.set_scheduling(
        first_account.as_str(),
        None,
        AccountWeight::new(100).expect("weight"),
    );
    store.set_scheduling(other_account, None, AccountWeight::new(1).expect("weight"));

    let resumed = Arc::clone(&provider)
        .execute(
            planned_request("openai", generation.clone()),
            context("req_cross_endpoint_resumed", CancellationToken::new()),
        )
        .await
        .expect("resumed responses");
    assert_eq!(
        resumed.metadata().provider_account_id().as_str(),
        other_account,
        "successful failover is shared back to Responses"
    );
    drop(resumed);
    for kind in [ImageRequestKind::Generation, ImageRequestKind::Edit] {
        let image = Operation::GenerateImage(ImageRequest::from_raw_json(
            kind,
            RawJsonPayload::new("openai", Bytes::from_static(br#"{"prompt":"image"}"#))
                .expect("image payload")
                .with_context({
                    let mut context =
                        Map::from_iter([("session_id".to_owned(), json!("shared-root"))]);
                    if let Some(thread_id) = thread_id {
                        context.insert("thread_id".to_owned(), json!(thread_id));
                    }
                    context
                }),
        ));
        assert_eq!(
            provider
                .request_observation(&image, &client_key)
                .continuation
                .affinity_hash,
            provider
                .request_observation(&generation, &client_key)
                .continuation
                .affinity_hash
        );
        let selected_image = Arc::clone(&provider)
            .execute(
                planned_provider_endpoint_request("openai", image),
                context("req_cross_endpoint_image", CancellationToken::new()),
            )
            .await
            .expect("image selection");
        assert_eq!(
            selected_image.metadata().provider_account_id().as_str(),
            other_account
        );
        drop(selected_image);
    }
    if thread_id.is_some() {
        let root_stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", root),
                context(
                    "req_cross_endpoint_root_after_child",
                    CancellationToken::new(),
                ),
            )
            .await
            .expect("root after child migration");
        assert_eq!(
            root_stream.metadata().provider_account_id().as_str(),
            other_account
        );
        drop(root_stream);
        assert_eq!(
            affinity.binding_count(),
            1,
            "root and child share one binding"
        );
    } else {
        let keys = affinity.lookup_keys();
        assert!(
            keys.iter().all(|key| key == &keys[0]),
            "all endpoints must use the same affinity key"
        );
    }
    assert_ne!(
        provider
            .request_observation(
                &generation,
                &ClientApiKeyId::new("different-client").expect("client key")
            )
            .continuation
            .affinity_hash,
        provider
            .request_observation(&generation, &client_key)
            .continuation
            .affinity_hash
    );
    let unrelated = Operation::Generate(generate_with_session_context("another-root", None, None));
    assert_ne!(
        provider
            .request_observation(&unrelated, &client_key)
            .continuation
            .affinity_hash,
        provider
            .request_observation(&generation, &client_key)
            .continuation
            .affinity_hash
    );
    server.verify().await;
}

#[tokio::test]
async fn standalone_search_preserves_wire_and_scopes_turn_metadata_to_the_selected_account() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    let request_body = br#"{ "id":"search-session", "future_session":"search-session", "model":"gpt-future", "commands":{"search_query":[{"q":"private query","future":9007199254740993}]}, "future":1, "future":2 }"#;
    let response_body = br#"{ "encrypted_output":"ciphertext", "output":"search result", "results":[{"type":"text_result","ref_id":"turn0search0","future":9007199254740993}] }"#;
    Mock::given(method("POST"))
        .and(path("/codex/alpha/search"))
        .and(header("originator", "codex_cli_rs"))
        .and(header("version", "0.144.0"))
        .and(header("accept", "*/*"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .insert_header("x-future-search-header", "preserved")
                .set_body_raw(response_body.to_vec(), "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let turn_metadata = r#"{"session_id":"session","thread_id":"thread","turn_id":"turn","installation_id":"client-installation","account_id":"client-account","future":true}"#;
    let payload = RawJsonPayload::new("openai", Bytes::from_static(request_body))
        .expect("search payload")
        .with_context(Map::from_iter([(
            "turn_metadata".to_owned(),
            json!(turn_metadata),
        )]));
    let operation = Operation::Search(StandaloneSearchRequest::from_raw_json(payload));
    let provider = provider_with_base_url(&store, server.uri());
    drop(
        provider
            .clone()
            .execute(
                planned_request(
                    "openai",
                    Operation::Generate(generate_with_session_context("session", None, None)),
                ),
                context("req_seed_search_root", CancellationToken::new()),
            )
            .await
            .unwrap(),
    );
    let mut stream = provider
        .execute(
            planned_provider_endpoint_request("openai", operation),
            context("req_search_contract", CancellationToken::new()),
        )
        .await
        .expect("prepare search provider stream");
    let mut raw_response = None;
    let mut completed = false;
    let mut observed_http_json = false;
    while let Some(event) = stream.next().await {
        let event = event.expect("search provider event");
        completed |= event
            .canonical_facts()
            .iter()
            .any(|event| matches!(event, GatewayEvent::Completed(_)));
        if let Some(raw) = event.wire_event().and_then(|wire| wire.raw_json_body()) {
            assert!(raw_response.replace(raw.clone()).is_none());
        }
        if let Some(observation) = event.response_observation() {
            observed_http_json |= observation.transport().as_str() == "http_json"
                && observation.status_code() == Some(200)
                && observation.client_headers().iter().any(|header| {
                    header.name() == "x-future-search-header"
                        && header.value().as_ref() == b"preserved"
                });
        }
    }

    assert!(completed);
    assert!(observed_http_json);
    assert_eq!(raw_response.as_deref(), Some(response_body.as_slice()));
    let requests = server.received_requests().await.expect("received requests");
    let request = requests.first().expect("single search request");
    assert_scoped_search_body(&request.body, request_body);
    let metadata_values = captured_header_values(request, "x-codex-turn-metadata");
    assert_eq!(metadata_values.len(), 1);
    let metadata: Value = serde_json::from_slice(&metadata_values[0]).expect("turn metadata JSON");
    assert_scoped_id(metadata["session_id"].as_str().unwrap(), "session");
    assert_scoped_id(metadata["thread_id"].as_str().unwrap(), "thread");
    assert_eq!(metadata["turn_id"], "turn");
    assert_eq!(metadata.get("future"), Some(&json!(true)));
    assert!(metadata.get("account_id").is_none());
    assert_ne!(
        metadata.get("installation_id"),
        Some(&json!("client-installation"))
    );
    server.verify().await;
}

#[tokio::test]
async fn standalone_search_returns_the_exact_upstream_error_response() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    let request_body =
        br#"{ "id":"search-session", "model":"gpt-future", "commands":{"open":[]} }"#;
    let response_body = br#"{ "error":{"message":"future search validation","type":"search_error","code":"future_code"}, "future":9007199254740993 }"#;
    Mock::given(method("POST"))
        .and(path("/codex/alpha/search"))
        .respond_with(
            ResponseTemplate::new(422)
                .insert_header("content-type", "application/problem+json")
                .insert_header("x-future-search-error", "preserved")
                .set_body_bytes(response_body.to_vec()),
        )
        .expect(1)
        .mount(&server)
        .await;

    let payload =
        RawJsonPayload::new("openai", Bytes::from_static(request_body)).expect("search payload");
    let operation = Operation::Search(StandaloneSearchRequest::from_raw_json(payload));
    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_provider_endpoint_request("openai", operation),
            context("req_search_error", CancellationToken::new()),
        )
        .await
        .expect("prepare search provider stream");
    let error = loop {
        match stream.next().await {
            Some(Ok(_)) => {}
            Some(Err(error)) => break error,
            None => panic!("search rejection must surface an upstream response"),
        }
    };

    assert_eq!(error.upstream_status(), Some(422));
    let response = error
        .client_visible_upstream_response()
        .expect("raw upstream search error response");
    assert_eq!(response.status(), 422);
    assert_eq!(
        response.content_type(),
        Some(b"application/problem+json".as_slice())
    );
    assert_eq!(response.body().as_ref(), response_body);
    assert!(response.headers().iter().any(|header| {
        header.name() == "x-future-search-error" && header.value().as_ref() == b"preserved"
    }));
    server.verify().await;
}

#[tokio::test]
async fn capacity_selection_error_preserves_classification_and_retry_after() {
    for snapshot in [false, true] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_capacity_busy").await;
        let leases = Arc::new(TestLeaseCoordinator::default());
        if snapshot {
            leases.signals.lock().unwrap().insert(
                ProviderAccountId::new("acct_capacity_busy").unwrap(),
                gateway_core::account::AccountRuntimeSignals {
                    in_flight: u32::MAX,
                    recent_requests: 0,
                    last_started_at: None,
                    quota_reset_at: None,
                    shift_usage: None,
                    quota_reset_windows: None,
                    quota_remaining_rank: None,
                    cooldown: None,
                    failure_rate_basis_points: None,
                    first_output_latency_ms: None,
                },
            );
        } else {
            *leases.busy.lock().unwrap() = true;
        }

        let error = match provider_with_leases(&store, leases)
            .execute(
                planned_request("openai", generate_operation()),
                context("req_capacity_busy", CancellationToken::new()),
            )
            .await
        {
            Ok(_) => panic!("busy account selection must fail"),
            Err(error) => error,
        };

        assert_eq!(
            (error.kind(), error.send_state(), error.retry_after()),
            (
                ProviderErrorKind::AccountCapacityUnavailable,
                UpstreamSendState::NotSent,
                (!snapshot).then_some(Duration::from_millis(25)),
            )
        );
    }
}

#[tokio::test]
async fn selection_infrastructure_errors_have_a_distinct_classification() {
    let store = Arc::new(MemoryAccountStore::default());
    store.fail_provider_listing();

    let error = match provider(&store)
        .execute(
            planned_request("openai", generate_operation()),
            context("req_selection_store_failure", CancellationToken::new()),
        )
        .await
    {
        Ok(_) => panic!("account store failure must fail selection"),
        Err(error) => error,
    };

    assert_eq!(
        (error.kind(), error.send_state()),
        (
            ProviderErrorKind::ProviderInfrastructureUnavailable,
            UpstreamSendState::NotSent,
        )
    );
    let diagnostic = error.diagnostic().unwrap();
    assert_eq!(diagnostic.stage(), Some("account_selection"));
    assert_eq!(diagnostic.code(), Some("account_store_unavailable"));
    assert_eq!(diagnostic.as_str(), "Codex account store is unavailable");
    use std::error::Error as _;
    let snapshot = error.stable_snapshot();
    let mut cause = snapshot.source().expect("selection source");
    while let Some(source) = cause.source() {
        cause = source;
    }
    let original = cause
        .downcast_ref::<std::io::Error>()
        .expect("original database cause");
    assert_eq!(original.kind(), std::io::ErrorKind::ConnectionRefused);
    assert_eq!(original.to_string(), "PRIVATE_DATABASE_CAUSE");
    assert!(!format!("{error:?} {error}").contains("PRIVATE_DATABASE_CAUSE"));
}

#[tokio::test]
async fn repeated_message_too_big_closes_keep_session_on_websocket() {
    const ACCOUNT_ID: &str = "acct_websocket_close";
    const CONVERSATION_ID: &str = "conversation-websocket-close-after-delivery";
    const SESSION_ID: &str = "committed-websocket-session";

    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, ACCOUNT_ID).await;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind WebSocket listener");
    let base_url = format!(
        "http://{}",
        listener.local_addr().expect("listener address")
    );
    let server = tokio::spawn(async move {
        for index in 0..3 {
            let (stream, _) = listener
                .accept()
                .await
                .expect("accept WebSocket connection");
            let mut websocket = accept_codex_test_websocket(stream).await;
            let _request = websocket
                .next()
                .await
                .expect("WebSocket request")
                .expect("valid WebSocket request");
            let prelude = if index == 0 {
                json!({"type": "codex.rate_limits"})
            } else {
                json!({"type": "response.created", "response": {
                    "id": "resp_before_committed_close", "model": "gpt-5.4"
                }})
            };
            websocket
                .send(Message::text(prelude.to_string()))
                .await
                .unwrap();
            if index == 2 {
                websocket
                    .send(Message::text(
                        json!({
                            "type": "response.output_text.delta", "delta": "partial output"
                        })
                        .to_string(),
                    ))
                    .await
                    .unwrap();
            }
            websocket
                .close(Some(CloseFrame {
                    code: CloseCode::Size,
                    reason: "message too big".into(),
                }))
                .await
                .expect("close WebSocket");
        }

        let (stream, _) = listener
            .accept()
            .await
            .expect("accept next-turn WebSocket connection");
        let mut websocket = accept_codex_test_websocket(stream).await;
        let _request = websocket
            .next()
            .await
            .expect("next-turn WebSocket request")
            .expect("valid next-turn WebSocket request");
        websocket
            .send(Message::Text(
                json!({
                    "type": "response.created",
                    "response": {
                        "id": "resp_after_committed_close",
                        "model": "gpt-5.4"
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("start next-turn WebSocket response");
        websocket
            .send(Message::Text(
                json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_after_committed_close",
                        "model": "gpt-5.4",
                        "status": "completed",
                        "output": [],
                        "usage": {
                            "input_tokens": 1,
                            "output_tokens": 1,
                            "total_tokens": 2
                        }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("complete next-turn WebSocket request");
    });

    let provider = provider_with_base_url_and_retry_budget(&store, base_url, 2);
    for index in 0..3 {
        let operation = Operation::Generate(generate_with_persisted_session_context(
            ACCOUNT_ID,
            CONVERSATION_ID,
            SESSION_ID,
            &format!("thread-{index}"),
        ));
        let mut stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", operation),
                context(
                    &format!("req_websocket_close_{index}"),
                    CancellationToken::new(),
                ),
            )
            .await
            .expect("prepare WebSocket provider stream");
        assert_eq!(stream.metadata().transport().as_str(), "websocket");
        let error = loop {
            match stream.next().await {
                Some(Ok(_)) => {}
                Some(Err(error)) => break error,
                None => panic!("WebSocket close must surface a provider error"),
            }
        };
        drop(stream);

        assert!(!format!("{error:?}").contains("message too big"));
        assert!(!error.to_string().contains("message too big"));
        // 上游 close 1009 是 RFC 6455 "message too big"：必须归因为请求自身问题，
        // 而不是 provider 传输故障（否则会被熔断器和换号逻辑误伤其他请求）
        assert_eq!(error.kind(), ProviderErrorKind::MessageTooBig);
        assert_eq!(error.send_state(), UpstreamSendState::Ambiguous);
        assert!(
            !error.allows_pre_delivery_retry(),
            "a close after the delivery boundary must not request a hidden replay"
        );
        let detail = error
            .client_visible_upstream_error()
            .expect("WebSocket close detail");
        assert_eq!(detail.message(), "message too big");
        assert_eq!(detail.code(), Some("message_too_big"));
        assert_eq!(detail.error_type(), Some("invalid_request_error"));
        assert!(error.upstream_code().is_none());
        let close: Value =
            serde_json::from_str(error.raw_upstream_error().unwrap().as_str()).unwrap();
        assert_eq!(close["type"], "websocket.close");
        assert_eq!(close["code"], 1009);
    }

    let second_operation = Operation::Generate(generate_with_persisted_session_context(
        ACCOUNT_ID,
        CONVERSATION_ID,
        SESSION_ID,
        "thread-after-closes",
    ));
    let mut next_stream = provider
        .execute(
            planned_request("openai", second_operation),
            context("req_after_committed_close", CancellationToken::new()),
        )
        .await
        .expect("post-delivery close must allow a fresh WebSocket client retry");
    assert_eq!(next_stream.metadata().transport().as_str(), "websocket");
    let mut retry_pool_observation = None;
    while let Some(event) = next_stream.next().await {
        let event = event.expect("next turn WebSocket response");
        if let Some(observation) = event.response_observation()
            && observation.transport().as_str() == "websocket"
        {
            retry_pool_observation = Some(observation.websocket_pool());
        }
    }
    assert_eq!(retry_pool_observation, Some(Some(WebSocketPoolKind::New)));
    server.await.expect("WebSocket server");
}

#[tokio::test]
async fn websocket_fast_path_miss_uses_http_and_keeps_background_preconnect() {
    const ACCOUNT_ID: &str = "acct_websocket_fast_path";
    const CONVERSATION_ID: &str = "conversation-websocket-fast-path";
    const SESSION_ID: &str = "websocket-fast-path-session";

    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, ACCOUNT_ID).await;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind upstream listener");
    let base_url = format!(
        "http://{}",
        listener.local_addr().expect("listener address")
    );
    let (preconnect_ready_tx, preconnect_ready_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (websocket_stream, _) = listener
            .accept()
            .await
            .expect("accept background WebSocket opening");
        let websocket = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let mut websocket = accept_codex_test_websocket(websocket_stream).await;
            assert!(
                timeout(Duration::from_millis(100), websocket.next())
                    .await
                    .is_err(),
                "background preconnect must not send the HTTP-fallback request payload"
            );
            preconnect_ready_tx
                .send(())
                .expect("signal background WebSocket readiness");
            let request = websocket
                .next()
                .await
                .expect("next request should reuse the background WebSocket")
                .expect("valid reused WebSocket request");
            let payload: Value =
                serde_json::from_str(request.to_text().expect("reused WebSocket request text"))
                    .expect("reused WebSocket request JSON");
            assert_eq!(payload.get("type"), Some(&json!("response.create")));
            websocket
                .send(Message::Text(
                    json!({
                        "type": "response.completed",
                        "response": {
                            "id": "resp_background_preconnect",
                            "model": "gpt-5.4",
                            "status": "completed",
                            "output": [],
                            "usage": {
                                "input_tokens": 1,
                                "output_tokens": 1,
                                "total_tokens": 2
                            }
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("complete reused WebSocket request");
        });

        let (mut http, _) = listener
            .accept()
            .await
            .expect("accept HTTP fallback request");
        let request = capture_http_request(&mut http).await;
        assert!(String::from_utf8_lossy(&request).starts_with("POST /codex/responses"));
        http.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nopenai-model: gpt-reported-by-upstream\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{CAPTURE_COMPLETED_SSE}",
                CAPTURE_COMPLETED_SSE.len()
            )
            .as_bytes(),
        )
        .await
        .expect("write HTTP fallback response");
        websocket.await.expect("background WebSocket server");
    });

    let provider = provider_with_base_url(&store, base_url);
    let operation = |thread_id| {
        Operation::Generate(generate_with_persisted_session_context(
            ACCOUNT_ID,
            CONVERSATION_ID,
            SESSION_ID,
            thread_id,
        ))
    };

    let mut first = Arc::clone(&provider)
        .execute(
            planned_request("openai", operation("thread-http-fallback")),
            context("req_fast_path_http", CancellationToken::new()),
        )
        .await
        .expect("prepare first provider stream");
    let mut first_transport = None;
    let mut first_decision = None;
    let mut first_timings = None;
    let mut first_http_version = None;
    while let Some(event) = first.next().await {
        let event = event.expect("fast-path miss must not surface as a provider error");
        if let Some(observation) = event.response_observation() {
            first_transport = Some(observation.transport().as_str().to_owned());
            first_timings = Some(observation.timings());
            first_http_version = observation.http_version();
            if let Some(provider_metadata) = observation.provider_metadata() {
                let metadata: Value = serde_json::from_str(provider_metadata.as_json())
                    .expect("OpenAI provider metadata JSON");
                assert_eq!(metadata["schemaVersion"], 2);
                for field in [
                    "attemptAccountId",
                    "attemptIndex",
                    "compact",
                    "httpVersion",
                    "effectiveModel",
                    "serviceTier",
                    "transportDecisionWaitMs",
                    "wsConnectMs",
                    "upstreamHeadersMs",
                    "firstEventMs",
                    "firstReasoningMs",
                    "firstTextMs",
                    "firstTokenMs",
                    "openaiProcessingMs",
                    "websocketPool",
                    "cfRay",
                ] {
                    assert!(
                        metadata.get(field).is_none(),
                        "duplicate metadata field {field}"
                    );
                }
                assert_eq!(metadata["upstreamStatus"], 200);
                assert!(metadata["requestSummary"].is_object());
                assert!(metadata["upstreamTraceHeaders"].is_array());
                first_decision = metadata
                    .get("transportDecision")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
            }
        }
    }
    assert_eq!(first_transport.as_deref(), Some("http_sse"));
    assert_eq!(first_decision.as_deref(), Some("http2_ws_budget_exhausted"));
    assert!(first_http_version.is_some());
    assert!(
        first_timings
            .expect("typed response timings")
            .first_event_ms
            .is_some()
    );

    preconnect_ready_rx
        .await
        .expect("background WebSocket should become ready");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let mut second = provider
        .execute(
            planned_request("openai", operation("thread-websocket-reuse")),
            context("req_background_ws_reuse", CancellationToken::new()),
        )
        .await
        .expect("prepare second provider stream");
    let mut second_transport = None;
    let mut second_pool = None;
    while let Some(event) = second.next().await {
        let event = event.expect("background WebSocket reuse should complete");
        if let Some(observation) = event.response_observation() {
            second_transport = Some(observation.transport().as_str().to_owned());
            second_pool = Some(observation.websocket_pool());
        }
    }
    assert_eq!(second_transport.as_deref(), Some("websocket"));
    assert_eq!(second_pool, Some(Some(WebSocketPoolKind::Reuse)));
    server.await.expect("HTTP and WebSocket upstream server");
}

#[tokio::test]
async fn connection_failure_preserves_io_cause_without_claiming_payload_was_sent() {
    use gateway_core::error::ProxyConnectionHint;
    for (websocket, proxy_hint) in [
        (false, None),
        (true, None),
        (false, Some(ProxyConnectionHint::Unreachable)),
        (false, Some(ProxyConnectionHint::CheckProxy)),
        (true, Some(ProxyConnectionHint::Unreachable)),
        (true, Some(ProxyConnectionHint::TunnelFailed)),
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_abrupt_disconnect").await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let tunnel_rejected = matches!(
            proxy_hint,
            Some(ProxyConnectionHint::TunnelFailed | ProxyConnectionHint::CheckProxy)
        );
        let rejection = if tunnel_rejected {
            Some(tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                assert!(
                    capture_http_request(&mut socket)
                        .await
                        .starts_with(b"CONNECT ")
                );
                socket
                    .write_all(
                        b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await
                    .unwrap();
            }))
        } else {
            drop(listener);
            None
        };
        if proxy_hint.is_some() {
            store.set_egress(
                "acct_abrupt_disconnect",
                Some(gateway_core::account::OutboundProxy::parse(&base_url).unwrap()),
                None,
            );
        }
        let operation = if websocket {
            Operation::Generate(generate_with_persisted_session_context(
                "acct_abrupt_disconnect",
                "conversation-refused",
                "session-refused",
                "turn-refused",
            ))
        } else {
            http_generate_operation()
        };
        // HTTP 客户端仅为 HTTPS 目标执行 CONNECT；代理可达但拒绝隧道不能归因为拨号失败
        let upstream = if !websocket && tunnel_rejected {
            "https://upstream.invalid".to_owned()
        } else {
            base_url
        };
        let mut stream = provider_with_base_url(&store, upstream)
            .execute(
                planned_request("openai", operation),
                context("req_connect_refused", CancellationToken::new()),
            )
            .await
            .expect("prepare provider stream");
        let error = loop {
            match stream.next().await {
                Some(Ok(_)) => {}
                Some(Err(error)) => break error,
                None => panic!("closed listener must fail"),
            }
        };
        let diagnostic = error.diagnostic().expect("connection diagnosis");
        assert_eq!(diagnostic.proxy_hint(), proxy_hint);
        assert_eq!(
            error.unreachable_proxy().is_some(),
            proxy_hint == Some(ProxyConnectionHint::Unreachable)
        );
        assert_eq!(
            error.allows_connection_rotation(),
            proxy_hint != Some(ProxyConnectionHint::TunnelFailed)
        );
        if let Some(rejection) = rejection {
            rejection.await.unwrap();
        }
        if matches!(proxy_hint, None | Some(ProxyConnectionHint::Unreachable)) {
            assert_eq!(diagnostic.code(), Some("connection_refused"));
        }
        assert_eq!(diagnostic.stage(), Some("connect"));
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert!(!diagnostic.as_str().contains("after payload send"));
        assert!(!diagnostic.as_str().contains("127.0.0.1"));
    }
}

#[tokio::test]
async fn abrupt_websocket_disconnect_preserves_diagnosis_and_ambiguous_send_state() {
    const ACCOUNT_ID: &str = "acct_abrupt_disconnect";
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, ACCOUNT_ID).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut websocket = accept_codex_test_websocket(stream).await;
        websocket.next().await.unwrap().unwrap();
        // 对端收到载荷后直接断开，不发送 Close 帧
    });
    let operation = Operation::Generate(generate_with_persisted_session_context(
        ACCOUNT_ID,
        "conversation-abrupt-disconnect",
        "session-abrupt-disconnect",
        "turn-abrupt-disconnect",
    ));
    let mut stream = provider_with_base_url(&store, base_url)
        .execute(
            planned_request("openai", operation),
            context("req_abrupt_disconnect", CancellationToken::new()),
        )
        .await
        .expect("prepare WebSocket provider stream");
    let error = loop {
        match stream.next().await {
            Some(Ok(_)) => {}
            Some(Err(error)) => break error,
            None => panic!("abrupt disconnect must surface a provider error"),
        }
    };
    server.await.unwrap();
    assert_eq!(error.kind(), ProviderErrorKind::Transport);
    assert_eq!(error.send_state(), UpstreamSendState::Ambiguous);
    assert!(!error.allows_connection_rotation());
    assert!(!error.replay_is_safe());
    assert!(
        matches!(error.pre_delivery_retry(), Some(PreDeliveryRetry::SameAccountTransportRetry { retry_index, .. }) if retry_index.get() == 1)
    );
    assert_eq!(
        error.diagnostic().map(|diagnostic| diagnostic.as_str()),
        Some(
            "OpenAI WebSocket disconnected without a closing handshake after payload send; result is ambiguous"
        ),
    );
}

#[tokio::test]
async fn websocket_midstream_error_frame_surfaces_upstream_message_after_delivery() {
    const ACCOUNT_ID: &str = "acct_ws_midstream_overload";
    const RESPONSE_ID: &str = "resp_midstream_overload";
    const OVERLOAD_MESSAGE: &str = "Our servers are currently overloaded. Please try again later.";

    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, ACCOUNT_ID).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let (release_error, error_released) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept WebSocket");
        let mut websocket = accept_codex_test_websocket(stream).await;
        let _request = websocket
            .next()
            .await
            .expect("WebSocket request")
            .expect("valid WebSocket request");
        // 真实生产观察：OpenAI 在流已开始后发送带原话的 `error` 帧再断连
        websocket
            .send(Message::Text(
                json!({
                    "type": "response.created",
                    "response": {"id": RESPONSE_ID, "model": "gpt-5.4", "status": "in_progress"}
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("send response.created");
        websocket
            .send(Message::Text(
                json!({
                    "type": "response.in_progress",
                    "response": {"id": RESPONSE_ID, "model": "gpt-5.4", "status": "in_progress"}
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("send response.in_progress");
        error_released
            .await
            .expect("prelude delivered to the client");
        websocket
            .send(Message::Text(
                json!({
                    "type": "error",
                    "error": {
                        "type": "service_unavailable_error",
                        "code": "server_is_overloaded",
                        "message": OVERLOAD_MESSAGE,
                        "param": null
                    },
                    "sequence_number": 2
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("send error frame");
        // 不发送任何终止事件，直接断开，模拟上游发完错误帧后的真实行为
    });

    let provider = provider_with_base_url(&store, base_url);
    let mut stream = provider
        .execute(
            planned_request("openai", generate_operation()),
            context("req_ws_midstream_overload", CancellationToken::new()),
        )
        .await
        .expect("prepare midstream-failure stream");
    for kind in ["response.created", "response.in_progress"] {
        let event = timeout(
            Duration::from_secs(2),
            precommit::next_client_event(&mut stream),
        )
        .await
        .expect("upstream prelude must reach the client");
        assert_eq!(event.wire_event().unwrap().event_type(), Some(kind));
    }
    release_error.send(()).unwrap();
    let mut failure = loop {
        match stream.next().await {
            Some(Ok(_)) => {}
            Some(Err(error)) => break error,
            None => panic!("midstream error frame must surface a typed failure"),
        }
    };
    server.abort();

    assert_eq!(
        failure.kind(),
        ProviderErrorKind::UpstreamCapacityUnavailable
    );
    assert_eq!(failure.send_state(), UpstreamSendState::Sent);
    // 交给 Core 的失败必须保留上游原话：客户端只能靠它知道失败原因
    let visible = failure
        .client_visible_upstream_error()
        .expect("overload frame must carry a client-visible upstream error");
    assert_eq!(visible.code(), Some("server_is_overloaded"));
    assert_eq!(visible.message(), OVERLOAD_MESSAGE);
    // 原始错误帧必须随失败一起交给交付边界（SSE 侧据此翻译成 response.failed）
    let atomic = failure.take_atomic_client_events();
    let error_frame = atomic
        .iter()
        .find_map(|event| {
            let wire = event.wire_event()?;
            (wire.event_type() == Some("error")).then(|| wire.data().clone())
        })
        .expect("atomic batch must carry the upstream error frame");
    assert_eq!(
        error_frame
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str),
        Some(OVERLOAD_MESSAGE)
    );
}

#[tokio::test]
async fn websocket_idle_timeout_diagnosis_survives_ambiguous_send_wrapping() {
    const ACCOUNT_ID: &str = "acct_abrupt_disconnect";
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, ACCOUNT_ID).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server =
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = accept_codex_test_websocket(stream).await;
            websocket.next().await.unwrap().unwrap();
            websocket.send(Message::Text(json!({
            "type": "response.created", "response": {"id": "resp_idle", "model": "gpt-5.4"},
        }).to_string().into())).await.unwrap();
            websocket
                .send(Message::Text(
                    json!({"type": "response.output_text.delta", "delta": "partial"})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            futures::future::pending::<()>().await;
        });
    let operation = Operation::Generate(generate_with_persisted_session_context(
        ACCOUNT_ID,
        "conversation-idle-timeout",
        "session-idle-timeout",
        "turn-idle-timeout",
    ));
    let mut stream = provider_with_base_url(&store, base_url)
        .execute(
            planned_request("openai", operation),
            context("req_idle_timeout", CancellationToken::new()),
        )
        .await
        .expect("prepare WebSocket provider stream");
    loop {
        let event = stream
            .next()
            .await
            .expect("partial response")
            .expect("valid partial response");
        if event
            .wire_event()
            .is_some_and(|wire| wire.event_type() == Some("response.output_text.delta"))
        {
            break;
        }
    }
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(300)).await;
    let error = loop {
        match stream.next().await {
            Some(Ok(_)) => {}
            Some(Err(error)) => break error,
            None => panic!("idle timeout must surface a provider error"),
        }
    };
    server.abort();
    assert_eq!(error.send_state(), UpstreamSendState::Ambiguous);
    assert!(!error.replay_is_safe());
    assert_eq!(error.pre_delivery_retry(), None);
    assert_eq!(
        error.diagnostic().and_then(|diagnostic| diagnostic.code()),
        Some("receive_idle_timeout")
    );
    assert_eq!(
        error.diagnostic().and_then(|diagnostic| diagnostic.stage()),
        Some("receive")
    );
    assert_eq!(
        error.diagnostic().map(|diagnostic| diagnostic.as_str()),
        Some("OpenAI WebSocket receive idle timeout after 300s"),
    );
}

#[tokio::test]
async fn ambiguous_websocket_close_reconnects_and_retains_native_continuation() {
    const ACCOUNT_ID: &str = "acct_websocket_close";
    const CONVERSATION_ID: &str = "conversation-websocket-ambiguous-close";
    const SESSION_ID: &str = "sticky-websocket-session";

    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, ACCOUNT_ID).await;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind WebSocket listener");
    let base_url = format!(
        "http://{}",
        listener.local_addr().expect("listener address")
    );
    let server = tokio::spawn(async move {
        let completed_response = |response_id: &str| {
            Message::Text(
                json!({
                    "type": "response.completed",
                    "response": {
                        "id": response_id,
                        "model": "gpt-5.4",
                        "status": "completed",
                        "output": [],
                        "usage": {
                            "input_tokens": 1,
                            "output_tokens": 1,
                            "total_tokens": 2
                        }
                    }
                })
                .to_string()
                .into(),
            )
        };
        let (stream, _) = listener
            .accept()
            .await
            .expect("accept WebSocket connection");
        let mut websocket = accept_codex_test_websocket(stream).await;
        let _request = websocket
            .next()
            .await
            .expect("WebSocket request")
            .expect("valid WebSocket request");
        for event in [
            json!({
                "type": "response.created",
                "response": {"id": "resp_structural", "model": "gpt-5.4"}
            }),
            json!({
                "type": "response.in_progress",
                "response": {"id": "resp_structural", "model": "gpt-5.4"}
            }),
        ] {
            websocket
                .send(Message::Text(event.to_string().into()))
                .await
                .expect("send structural WebSocket event");
        }
        websocket
            .send(Message::Text(
                json!({
                    "type": "response.in_progress",
                    "output_index": 0,
                    "item": {
                        "id": "msg_structural",
                        "type": "message",
                        "role": "assistant",
                        "status": "in_progress",
                        "content": []
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("send structural output event");
        websocket
            .close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: "".into(),
            }))
            .await
            .expect("close WebSocket before terminal event");

        let (stream, _) = listener
            .accept()
            .await
            .expect("accept new pooled WebSocket");
        let mut websocket = accept_codex_test_websocket(stream).await;
        let _request = websocket
            .next()
            .await
            .expect("fresh WebSocket request")
            .expect("valid fresh WebSocket request");
        websocket
            .send(Message::Text(
                json!({
                    "type": "response.created",
                    "response": {"id": "resp_fresh_retry", "model": "gpt-5.4"}
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("start fresh WebSocket response");
        websocket
            .send(completed_response("resp_fresh_retry"))
            .await
            .expect("complete fresh WebSocket request");

        let request = websocket
            .next()
            .await
            .expect("same-session continuation request")
            .expect("valid same-session continuation request");
        let payload: Value = serde_json::from_str(
            request
                .to_text()
                .expect("same-session continuation request text"),
        )
        .expect("same-session continuation request JSON");
        assert_eq!(
            payload.get("previous_response_id"),
            Some(&json!("resp_fresh_retry"))
        );
        websocket
            .send(completed_response("resp_external_continuation"))
            .await
            .expect("complete same-session continuation request");

        let (stream, _) = listener
            .accept()
            .await
            .expect("accept other-session WebSocket connection");
        let mut websocket = accept_codex_test_websocket(stream).await;
        let _request = websocket
            .next()
            .await
            .expect("other-session WebSocket request")
            .expect("valid other-session WebSocket request");
        websocket
            .send(completed_response("resp_other_session"))
            .await
            .expect("complete other-session WebSocket request");
    });

    let provider = provider_with_base_url_and_retry_budget(&store, base_url, 2);
    let mut saw_websocket_observation = false;
    let operation = Operation::Generate(generate_with_persisted_session_context(
        ACCOUNT_ID,
        CONVERSATION_ID,
        SESSION_ID,
        "thread-first",
    ));
    let mut stream = Arc::clone(&provider)
        .execute(
            planned_request("openai", operation),
            context("req_websocket_normal_close", CancellationToken::new()),
        )
        .await
        .expect("prepare WebSocket provider stream");
    let error = loop {
        match stream.next().await {
            Some(Ok(event)) => {
                if let Some(observation) = event.response_observation() {
                    saw_websocket_observation = true;
                    assert_eq!(observation.status_code(), None);
                    if let Some(provider_metadata) = observation.provider_metadata() {
                        let metadata: Value = serde_json::from_str(provider_metadata.as_json())
                            .expect("OpenAI provider metadata JSON");
                        assert_eq!(
                            metadata.get("upstreamStatus").and_then(Value::as_u64),
                            Some(101),
                            "successful upgrade remains provider-owned diagnostics"
                        );
                    }
                }
                assert!(
                    !event.has_client_event() || event.is_replayable_prelude(),
                    "delivered preludes preserve the replay boundary"
                );
            }
            Some(Err(error)) => break error,
            None => panic!("WebSocket close must surface a provider error"),
        }
    };
    drop(stream);

    assert!(saw_websocket_observation);
    assert_eq!(error.send_state(), UpstreamSendState::Ambiguous);
    assert!(
        matches!(error.pre_delivery_retry(), Some(PreDeliveryRetry::SameAccountTransportRetry { retry_index, .. }) if retry_index.get() == 1)
    );
    assert!(error.upstream_code().is_none());
    let close: Value = serde_json::from_str(error.raw_upstream_error().unwrap().as_str()).unwrap();
    assert_eq!(close["type"], "websocket.close");
    assert_eq!(close["code"], 1000);
    assert_eq!(
        error.diagnostic().and_then(|diagnostic| diagnostic.code()),
        Some("upstream_close")
    );
    assert_eq!(
        error.diagnostic().map(|diagnostic| diagnostic.as_str()),
        Some(
            "OpenAI WebSocket closed before a terminal response (close code 1000); last event type: response.in_progress"
        )
    );
    let raw_close: Value = serde_json::from_str(
        error
            .raw_upstream_error()
            .expect("raw WebSocket close")
            .as_str(),
    )
    .expect("raw WebSocket close JSON");
    assert_eq!(raw_close.get("type"), Some(&json!("websocket.close")));
    assert_eq!(raw_close.get("code"), Some(&json!(1000)));
    assert_eq!(raw_close.get("reason"), Some(&json!("")));
    assert_eq!(
        raw_close.get("last_event_type"),
        Some(&json!("response.in_progress"))
    );
    let connection = error
        .connection_observation()
        .expect("normal close should retain its connection lifecycle observation");
    assert_eq!(connection.exit_reason(), "normal_close");
    assert!(connection.age_ms() >= connection.idle_ms());

    let second_operation = Operation::Generate(generate_with_persisted_session_context(
        ACCOUNT_ID,
        CONVERSATION_ID,
        SESSION_ID,
        "thread-second",
    ));
    let mut fresh_stream = Arc::clone(&provider)
        .execute(
            planned_request("openai", second_operation),
            context("req_websocket_fresh_retry", CancellationToken::new()),
        )
        .await
        .expect("same session should prepare a fresh WebSocket stream");
    assert_eq!(fresh_stream.metadata().transport().as_str(), "websocket");
    let mut fresh_pool_observation = None;
    let mut recovered_session = None;
    while let Some(event) = fresh_stream.next().await {
        let event = event.expect("fresh WebSocket response");
        if let Some(update) = event.session_update() {
            recovered_session = Some(update.clone());
        }
        if let Some(observation) = event.response_observation()
            && observation.transport().as_str() == "websocket"
        {
            fresh_pool_observation = Some(observation.websocket_pool());
        }
    }
    assert_eq!(fresh_pool_observation, Some(Some(WebSocketPoolKind::New)));
    let recovered_session = recovered_session.expect("recovered session");
    assert_eq!(
        recovered_session.payload().get("continuation_scope"),
        Some(&json!("connection_local"))
    );
    drop(fresh_stream);

    let continuation_operation = Operation::Generate(
        generate_with_session_context(
            "sticky-websocket-session",
            Some("sticky-websocket-session"),
            None,
        )
        .with_provider_session_state(recovered_session),
    );
    let mut continuation_stream = Arc::clone(&provider)
        .execute(
            planned_request("openai", continuation_operation),
            pinned_continuation_context(
                "req_recovered_continuation",
                ACCOUNT_ID,
                "resp_fresh_retry",
                "resp_fresh_retry",
                1,
                ContinuationAttempt::Native,
            ),
        )
        .await
        .expect("recovered pooled socket must support native continuation");
    assert_eq!(
        continuation_stream.metadata().transport().as_str(),
        "websocket"
    );
    while let Some(event) = continuation_stream.next().await {
        event.expect("same-session continuation WebSocket response");
    }
    drop(continuation_stream);

    let other_operation = Operation::Generate(generate_with_session_context(
        "other-websocket-session",
        Some("other-websocket-session"),
        None,
    ));
    let mut other_stream = Arc::clone(&provider)
        .execute(
            planned_request("openai", other_operation),
            context("req_other_session_websocket", CancellationToken::new()),
        )
        .await
        .expect("another session should still prepare a WebSocket stream");
    assert_eq!(other_stream.metadata().transport().as_str(), "websocket");
    while let Some(event) = other_stream.next().await {
        event.expect("other-session WebSocket response");
    }
    drop(other_stream);

    let warmup_operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                ("input".to_owned(), json!("warm up")),
                ("session_id".to_owned(), json!("sticky-websocket-session")),
                ("generate".to_owned(), json!(false)),
                ("store".to_owned(), json!(false)),
            ]),
        )
        .expect("warmup payload"),
    ));
    let warmup_stream = provider
        .execute(
            planned_request("openai", warmup_operation),
            context(
                "req_sticky_session_required_warmup",
                CancellationToken::new(),
            ),
        )
        .await
        .expect("required warmup must remain on WebSocket");
    assert_eq!(warmup_stream.metadata().transport().as_str(), "websocket");
    drop(warmup_stream);
    server.await.expect("WebSocket and HTTP server");
}

#[tokio::test]
async fn repeated_websocket_failures_exhaust_budget_then_use_http_and_report_http_failure() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_websocket_close").await;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let base_url = format!(
        "http://{}",
        listener.local_addr().expect("listener address")
    );
    let server = tokio::spawn(async move {
        for code in [1000, 1001, 1011] {
            let (stream, _) = listener.accept().await.expect("accept websocket");
            let mut websocket = accept_codex_test_websocket(stream).await;
            websocket
                .next()
                .await
                .expect("request")
                .expect("valid frame");
            websocket
                .close(Some(CloseFrame {
                    code: CloseCode::from(code),
                    reason: "".into(),
                }))
                .await
                .expect("close websocket");
        }
        for status in [200, 503] {
            let (mut http, _) = listener.accept().await.expect("accept HTTP fallback");
            assert!(
                String::from_utf8_lossy(&capture_http_request(&mut http).await)
                    .starts_with("POST /codex/responses")
            );
            let body = if status == 200 {
                CAPTURE_COMPLETED_SSE
            } else {
                r#"{"error":{"code":"server_error","message":"unavailable"}}"#
            };
            http.write_all(format!("HTTP/1.1 {status} Response\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.expect("HTTP response");
        }
    });
    let provider = provider_with_base_url_and_retry_budget(&store, base_url, 2);
    for index in 0..3 {
        let operation = Operation::Generate(generate_with_persisted_session_context(
            "acct_websocket_close",
            "conversation-repeated-close",
            "repeated-close",
            "turn",
        ));
        let mut stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", operation),
                context(
                    &format!("req_repeated_close_{index}"),
                    CancellationToken::new(),
                ),
            )
            .await
            .expect("prepare stream");
        assert_eq!(stream.metadata().transport().as_str(), "websocket");
        let error = loop {
            match stream.next().await {
                Some(Ok(_)) => {}
                Some(Err(error)) => break error,
                None => panic!("close must fail"),
            }
        };
        assert_eq!(error.send_state(), UpstreamSendState::Ambiguous);
        if index < 2 {
            assert!(matches!(
                error.pre_delivery_retry(),
                Some(PreDeliveryRetry::SameAccountTransportRetry { .. })
            ));
        } else {
            assert_eq!(
                error.pre_delivery_retry(),
                Some(PreDeliveryRetry::SameAccountTransportFallback)
            );
        }
        assert!(!error.replay_is_safe());
    }
    for index in 0..2 {
        let operation = Operation::Generate(generate_with_persisted_session_context(
            "acct_websocket_close",
            "conversation-repeated-close",
            "repeated-close",
            "turn",
        ));
        let mut stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", operation),
                context(
                    &format!("req_http_after_ws_{index}"),
                    CancellationToken::new(),
                ),
            )
            .await
            .expect("prepare HTTP");
        assert_eq!(stream.metadata().transport().as_str(), "http_sse");
        let mut failure = None;
        while let Some(event) = stream.next().await {
            if let Err(error) = event {
                failure = Some(error);
                break;
            }
        }
        if index == 0 {
            assert!(failure.is_none());
        } else {
            let failure = failure.expect("HTTP failure is final transport result");
            assert_eq!(failure.upstream_status(), Some(503));
            assert!(!matches!(
                failure.pre_delivery_retry(),
                Some(
                    PreDeliveryRetry::SameAccountTransportRetry { .. }
                        | PreDeliveryRetry::SameAccountTransportFallback
                )
            ));
        }
    }
    // 持续请求只刷新空闲时间，不能推迟临时降级的恢复期限
    tokio::time::pause();
    for (elapsed, transport, expected) in [
        (240, AttemptTransport::Default, "http_sse"),
        (60, AttemptTransport::Fallback, "http_sse"),
        (0, AttemptTransport::Retry(NonZeroU32::MIN), "http_sse"),
        (0, AttemptTransport::Default, "websocket"),
    ] {
        tokio::time::advance(Duration::from_secs(elapsed)).await;
        let operation = Operation::Generate(generate_with_persisted_session_context(
            "acct_websocket_close",
            "conversation-repeated-close",
            "repeated-close",
            "turn",
        ));
        let stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", operation),
                context("req_retry_after_cooldown", CancellationToken::new())
                    .with_transport(transport),
            )
            .await
            .unwrap();
        assert_eq!(stream.metadata().transport().as_str(), expected);
    }
    server.await.expect("server");
}

#[tokio::test]
async fn websocket_upgrade_required_immediately_enables_session_http_fallback() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_websocket_close").await;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind upstream listener");
    let base_url = format!(
        "http://{}",
        listener.local_addr().expect("listener address")
    );
    let server = tokio::spawn(async move {
        let (mut opening, _) = listener.accept().await.expect("accept WS opening");
        let request = capture_http_request(&mut opening).await;
        assert!(String::from_utf8_lossy(&request).starts_with("GET /codex/responses"));
        let body = r#"{"error":{"code":"upgrade_required","message":"use HTTP"}}"#;
        opening
            .write_all(
                format!(
                    "HTTP/1.1 426 Upgrade Required\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .expect("write 426 response");

        let (mut http, _) = listener.accept().await.expect("accept sticky HTTP request");
        let request = capture_http_request(&mut http).await;
        assert!(String::from_utf8_lossy(&request).starts_with("POST /codex/responses"));
        http.write_all(
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{CAPTURE_COMPLETED_SSE}",
                CAPTURE_COMPLETED_SSE.len()
            )
            .as_bytes(),
        )
        .await
        .expect("write HTTP fallback response");
    });

    let provider = provider_with_base_url(&store, base_url);
    let operation = || {
        Operation::Generate(generate_with_session_context(
            "sticky-websocket-session",
            Some("sticky-websocket-session"),
            None,
        ))
    };
    let mut first = Arc::clone(&provider)
        .execute(
            planned_request("openai", operation()),
            context("req_upgrade_required", CancellationToken::new()),
        )
        .await
        .expect("prepare WebSocket stream");
    assert!(
        provider
            .recovered_session_transport(first.metadata().transport())
            .is_none()
    );
    let error = loop {
        match first.next().await {
            Some(Ok(_)) => {}
            Some(Err(error)) => break error,
            None => panic!("426 opening must surface a fallback signal"),
        }
    };
    assert_eq!(error.upstream_status(), Some(426));
    assert_eq!(
        error.pre_delivery_retry(),
        Some(PreDeliveryRetry::SameAccountTransportFallback)
    );
    drop(first);

    let mut second = Arc::clone(&provider)
        .execute(
            planned_request("openai", operation()),
            context("req_upgrade_required_next_turn", CancellationToken::new()),
        )
        .await
        .expect("same session should select HTTP");
    assert_eq!(second.metadata().transport().as_str(), "http_sse");
    assert_eq!(
        provider
            .recovered_session_transport(second.metadata().transport())
            .unwrap()
            .as_str(),
        "websocket"
    );
    while let Some(event) = second.next().await {
        event.expect("HTTP fallback response");
    }
    tokio::time::pause();
    for index in 0..3 {
        tokio::time::advance(Duration::from_secs(5 * 60 * 60)).await;
        let stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", operation()),
                context(
                    &format!("req_active_http_session_{index}"),
                    CancellationToken::new(),
                ),
            )
            .await
            .expect("prepare active session");
        assert_eq!(stream.metadata().transport().as_str(), "http_sse");
    }
    let unrelated = Arc::clone(&provider)
        .execute(
            planned_request(
                "openai",
                Operation::Generate(generate_with_session_context(
                    "unrelated-session",
                    None,
                    None,
                )),
            ),
            context("req_unrelated_session", CancellationToken::new()),
        )
        .await
        .expect("prepare unrelated session");
    assert_eq!(unrelated.metadata().transport().as_str(), "websocket");
    tokio::time::advance(Duration::from_secs(8 * 60 * 60)).await;
    let expired = provider
        .execute(
            planned_request("openai", operation()),
            context("req_expired_http_session", CancellationToken::new()),
        )
        .await
        .expect("prepare expired session");
    assert_eq!(expired.metadata().transport().as_str(), "websocket");
    server.await.expect("upstream server");
}

#[tokio::test]
async fn advertised_size_fallback_preserves_next_request_websocket_for_all_credentials() {
    check_request_size_fallback(true).await;
}

#[tokio::test]
async fn early_size_close_preserves_next_request_websocket_for_all_credentials() {
    check_request_size_fallback(false).await;
}

async fn check_request_size_fallback(advertised: bool) {
    for api_key in [false, true] {
        for downstream_websocket in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut websocket =
                    crate::transport::accept_codex_test_websocket_with(socket, |_, response| {
                        if advertised {
                            response.headers_mut().insert(
                                "x-codex-websocket-max-message-bytes",
                                "1".parse().unwrap(),
                            );
                        }
                    })
                    .await;
                if advertised {
                    while let Some(Ok(message)) = websocket.next().await {
                        assert!(!message.is_text(), "advertised limit must precede upload");
                    }
                } else {
                    assert!(websocket.next().await.unwrap().unwrap().is_text());
                    // 慢上传可以超过发送前建连预算，上游明确拒绝后仍应完成本次 HTTP 恢复
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(31)).await;
                    tokio::time::resume();
                    websocket
                        .close(Some(CloseFrame {
                            code: CloseCode::Size,
                            reason: "too large".into(),
                        }))
                        .await
                        .unwrap();
                }
                let (mut http, _) = listener.accept().await.unwrap();
                let request = crate::transport::read_http_request_with_body(&mut http).await;
                assert!(request.starts_with(b"POST "));
                http.write_all(format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    CAPTURE_COMPLETED_SSE.len(), CAPTURE_COMPLETED_SSE,
                ).as_bytes()).await.unwrap();
                drop(http);
                let (socket, _) = listener.accept().await.unwrap();
                let mut websocket =
                    crate::transport::accept_codex_test_websocket_with(socket, |_, response| {
                        response.headers_mut().insert(
                            "x-codex-websocket-max-message-bytes",
                            "131072".parse().unwrap(),
                        );
                    })
                    .await;
                assert!(websocket.next().await.unwrap().unwrap().is_text());
                websocket
                    .send(Message::Text(
                        crate::transport::completed_websocket_response("resp_small", 1, 1).into(),
                    ))
                    .await
                    .unwrap();
            });
            let store = Arc::new(MemoryAccountStore::default());
            if api_key {
                store
                    .seed_api_key(
                        "acct_provider_contract",
                        base_url.clone(),
                        provider_openai::credential::ResponsesTransport::PreferWebsocket,
                    )
                    .await;
            } else {
                create_account(&store, "acct_provider_contract").await;
            }
            let provider = provider_with_base_url(&store, base_url);
            for index in 0..2 {
                let mut payload = ProtocolPayload::json_object(
                    "openai",
                    Map::from_iter([
                        ("model".to_owned(), json!("gpt-5.4")),
                        ("input".to_owned(), json!([])),
                        ("session_id".to_owned(), json!("size-fallback-session")),
                        ("store".to_owned(), json!(false)),
                    ]),
                )
                .unwrap();
                if downstream_websocket {
                    payload = payload.with_context(Map::from_iter([(
                        "downstream_websocket_connection_id".to_owned(),
                        json!(format!("ws_size_{index}")),
                    )]));
                }
                let request_context = RequestAttemptContext::new(
                    ModelRequestId::new(format!("req_size_{index}")).unwrap(),
                    ClientApiKeyId::new("key_openai_contract").unwrap(),
                )
                .with_request_location(Some(global_request_location()))
                .with_connection_budget(
                    gateway_core::engine::connection::ConnectionBudget::with_clock(|| {
                        tokio::time::Instant::now().into_std()
                    }),
                );
                let context = AttemptContext::new(
                    request_context,
                    NonZeroU32::MIN,
                    SystemTime::now() + Duration::from_secs(120),
                    account_policy(),
                    AccountAttemptContext::new(BTreeSet::new(), None, None)
                        .with_account_scope(contract_account_scope()),
                    None,
                    CancellationToken::new(),
                );
                let mut stream = Arc::clone(&provider)
                    .execute(
                        planned_request(
                            "openai",
                            Operation::Generate(
                                GenerateRequest::from_protocol_payload(payload)
                                    .with_provider_session_state(
                                        ProviderSessionState::new(
                                            "openai",
                                            Map::from_iter([
                                                (
                                                    "account_id".to_owned(),
                                                    json!("acct_provider_contract"),
                                                ),
                                                (
                                                    "conversation_id".to_owned(),
                                                    json!("size-fallback-conversation"),
                                                ),
                                                (
                                                    "continuation_scope".to_owned(),
                                                    json!("persisted"),
                                                ),
                                            ]),
                                        )
                                        .unwrap(),
                                    ),
                            ),
                        ),
                        context,
                    )
                    .await
                    .unwrap();
                let mut completed = false;
                while let Some(event) = stream.next().await {
                    let event = event.unwrap();
                    let terminal = event
                        .wire_event()
                        .is_some_and(|wire| wire.event_type() == Some("response.completed"));
                    assert_eq!(event.prefers_websocket_reconnect(), terminal && index == 0);
                    completed |= terminal;
                }
                assert!(completed);
            }
            server.await.unwrap();
        }
    }
}

#[tokio::test]
async fn size_rejection_on_reused_connection_requests_client_replay() {
    for advertised in [true, false] {
        check_oversized_continuation(advertised).await;
    }
}

async fn check_oversized_continuation(advertised: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut websocket =
            crate::transport::accept_codex_test_websocket_with(socket, |_, response| {
                if advertised {
                    response.headers_mut().insert(
                        "x-codex-websocket-max-message-bytes",
                        "2048".parse().unwrap(),
                    );
                }
            })
            .await;
        assert!(websocket.next().await.unwrap().unwrap().is_text());
        websocket
            .send(Message::Text(
                crate::transport::completed_websocket_response("resp_size_seed", 1, 1).into(),
            ))
            .await
            .unwrap();
        if advertised {
            while let Some(Ok(message)) = websocket.next().await {
                assert!(!message.is_text(), "advertised limit must precede upload");
            }
        } else {
            assert!(websocket.next().await.unwrap().unwrap().is_text());
            websocket
                .close(Some(CloseFrame {
                    code: CloseCode::Size,
                    reason: "too large".into(),
                }))
                .await
                .unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    });
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let provider = provider_with_base_url(&store, base_url);
    let mut body = Map::from_iter([
        ("model".to_owned(), json!("gpt-5.4")),
        ("input".to_owned(), json!([])),
        ("session_id".to_owned(), json!("size-native-session")),
        ("store".to_owned(), json!(false)),
    ]);
    let operation = |body: Map<String, Value>, state: Option<ProviderSessionState>| {
        let payload = ProtocolPayload::json_object("openai", body)
            .unwrap()
            .with_context(Map::from_iter([(
                "downstream_websocket_connection_id".to_owned(),
                json!("ws_size_native"),
            )]));
        let mut generate = GenerateRequest::from_protocol_payload(payload);
        generate = generate.with_provider_session_state(state.unwrap_or_else(|| {
            ProviderSessionState::new(
                "openai",
                Map::from_iter([
                    ("account_id".to_owned(), json!("acct_provider_contract")),
                    (
                        "conversation_id".to_owned(),
                        json!("size-native-conversation"),
                    ),
                    ("continuation_scope".to_owned(), json!("persisted")),
                ]),
            )
            .unwrap()
        }));
        Operation::Generate(generate)
    };
    let mut first = Arc::clone(&provider)
        .execute(
            planned_request("openai", operation(body.clone(), None)),
            context("req_size_seed", CancellationToken::new()),
        )
        .await
        .unwrap();
    let mut state = None;
    while let Some(event) = first.next().await {
        if let Some(update) = event.unwrap().session_update() {
            state = Some(update.clone());
        }
    }
    drop(first);
    let state = state.expect("connection-local continuation state");
    assert_eq!(state.payload()["continuation_scope"], "connection_local");
    body.insert("previous_response_id".to_owned(), json!("resp_size_seed"));
    body.insert(
        "input".to_owned(),
        json!([{"type":"function_call_output","call_id":"call_size","output":"x".repeat(4096)}]),
    );
    let mut continuation = provider
        .execute(
            planned_request("openai", operation(body, Some(state))),
            pinned_continuation_context(
                "req_size_continuation",
                "acct_provider_contract",
                "resp_size_seed",
                "resp_size_seed",
                1,
                ContinuationAttempt::Native,
            ),
        )
        .await
        .unwrap();
    let error = loop {
        if let Err(error) = continuation.next().await.expect("continuation rejection") {
            break error;
        }
    };
    assert_eq!(
        error.kind(),
        ProviderErrorKind::ContinuationRecoveryRequired
    );
    assert_eq!(
        error.send_state(),
        if advertised {
            UpstreamSendState::NotSent
        } else {
            UpstreamSendState::Ambiguous
        }
    );
    assert_eq!(
        error.continuation_unavailable_reason(),
        Some("transport_payload_too_large")
    );
    assert_eq!(
        error.continuation_recovery_disposition(),
        Some(ContinuationRecoveryDisposition::ClientReplayRequired)
    );
    assert_eq!(
        error.client_visible_upstream_error().unwrap().code(),
        Some("previous_response_not_found")
    );
    assert!(error.upstream_status().is_none());
    if advertised {
        assert!(error.raw_upstream_error().is_none());
    } else {
        let close: Value =
            serde_json::from_str(error.raw_upstream_error().unwrap().as_str()).unwrap();
        assert_eq!(close["code"], 1009);
    }
    assert!(!error.allows_pre_delivery_retry());
    drop(continuation);
    server.await.unwrap();
}

#[tokio::test]
async fn oversized_websocket_http_response_continues_with_client_tool_history_replay() {
    fn ws_operation(
        body: Map<String, Value>,
        connection_id: &str,
        state: Option<ProviderSessionState>,
    ) -> Operation {
        let payload = ProtocolPayload::json_object("openai", body)
            .unwrap()
            .with_context(Map::from_iter([(
                "downstream_websocket_connection_id".to_owned(),
                json!(connection_id),
            )]));
        let mut generate = GenerateRequest::from_protocol_payload(payload);
        generate = generate.with_provider_session_state(state.unwrap_or_else(|| {
            ProviderSessionState::new(
                "openai",
                Map::from_iter([
                    ("account_id".to_owned(), json!("acct_provider_contract")),
                    (
                        "conversation_id".to_owned(),
                        json!("size-native-conversation"),
                    ),
                    ("continuation_scope".to_owned(), json!("persisted")),
                ]),
            )
            .unwrap()
        }));
        Operation::Generate(generate)
    }

    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    Mock::given(method("POST")).and(path("/codex/responses"))
        .respond_with(|request: &wiremock::Request| {
            let body = captured_request_body(request);
            let has_tool_output = body["input"].as_array().unwrap().iter().any(|item| item["type"] == "function_call_output");
            let event = if has_tool_output {
                CAPTURE_COMPLETED_SSE.to_owned()
            } else {
                format!("event: response.completed\ndata: {}\n\n", json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_large_ws_http", "model": "gpt-5.4", "status": "completed", "store": false,
                        "output": [{"type": "function_call", "id": "fc_large", "call_id": "call_large", "name": "inspect", "arguments": "{}", "status": "completed"}],
                        "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
                    }
                }))
            };
            ResponseTemplate::new(200).insert_header("content-type", "text/event-stream").insert_header("connection", "close").set_body_string(event)
        }).expect(2).mount(&server).await;
    let mut body = Map::from_iter([
        ("model".to_owned(), json!("gpt-5.4")),
        ("instructions".to_owned(), json!("x".repeat(4096))),
        (
            "input".to_owned(),
            json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "inspect"}]}]),
        ),
        (
            "tools".to_owned(),
            json!([{"type": "function", "name": "inspect", "parameters": {"type": "object"}}]),
        ),
        ("session_id".to_owned(), json!("large-ws-http-session")),
        ("store".to_owned(), json!(false)),
    ]);
    let mut first_body = body.clone();
    first_body["input"][0]["content"][0]["prompt_cache_breakpoint"] = json!({"type":"auto"});
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let http_address = *server.address();
    let upstream = tokio::spawn(async move {
        for _ in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            let mut websocket =
                crate::transport::accept_codex_test_websocket_with(socket, |_, response| {
                    response
                        .headers_mut()
                        .insert("x-codex-websocket-max-message-bytes", "1".parse().unwrap());
                })
                .await;
            while let Some(Ok(message)) = websocket.next().await {
                assert!(!message.is_text());
            }
            let (mut incoming, _) = listener.accept().await.unwrap();
            let mut outgoing = TcpStream::connect(http_address).await.unwrap();
            tokio::io::copy_bidirectional(&mut incoming, &mut outgoing)
                .await
                .unwrap();
        }
    });
    let provider = provider_with_base_url(&store, base_url);
    let mut first = Arc::clone(&provider)
        .execute(
            planned_request("openai", ws_operation(first_body, "ws_first", None)),
            context("req_large_ws_first", CancellationToken::new()),
        )
        .await
        .expect("prepare large WS request over HTTP");
    let mut state = None;
    let mut output = None;
    while let Some(event) = first.next().await {
        let event = event.expect("HTTP tool response");
        if let Some(update) = event.session_update() {
            state = Some(update.clone());
        }
        if let Some(wire) = event.wire_event()
            && wire.event_type() == Some("response.completed")
        {
            assert!(event.prefers_websocket_reconnect());
            output = wire.data().pointer("/response/output").cloned();
        }
    }
    drop(first);
    let state = state.expect("HTTP response publishes replay requirement");
    assert_eq!(state.payload()["continuation_scope"], "replay_required");
    let tool_output =
        json!({"type": "function_call_output", "call_id": "call_large", "output": "done"});
    let delta = Map::from_iter([
        ("model".to_owned(), json!("gpt-5.4")),
        ("input".to_owned(), json!([tool_output.clone()])),
        (
            "previous_response_id".to_owned(),
            json!("resp_large_ws_http"),
        ),
        ("store".to_owned(), json!(false)),
    ]);
    let http_delta = GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", delta.clone()).unwrap(),
    )
    .with_provider_session_state(state.clone());
    for operation in [
        ws_operation(delta, "ws_first", Some(state)),
        Operation::Generate(http_delta),
    ] {
        let error = Arc::clone(&provider)
            .execute(
                planned_request("openai", operation),
                pinned_continuation_context(
                    "req_large_ws_delta",
                    "acct_provider_contract",
                    "resp_large_ws_http",
                    "resp_large_ws_http",
                    1,
                    ContinuationAttempt::Native,
                ),
            )
            .await
            .err()
            .expect("HTTP store=false delta requires client replay");
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert_eq!(
            error.client_visible_upstream_error().unwrap().code(),
            Some("previous_response_not_found")
        );
        assert_eq!(
            error.continuation_recovery_disposition(),
            Some(ContinuationRecoveryDisposition::ClientReplayRequired)
        );
    }
    let first_requests = server.received_requests().await.unwrap();
    assert_eq!(first_requests.len(), 1);
    assert_eq!(
        captured_request_body(&first_requests[0])["input"],
        body["input"]
    );

    let input = body.get_mut("input").unwrap().as_array_mut().unwrap();
    input.extend(output.unwrap().as_array().unwrap().iter().cloned());
    input.push(tool_output);
    let mut replay = provider
        .execute(
            planned_request("openai", ws_operation(body.clone(), "ws_reconnected", None)),
            context("req_large_ws_replay", CancellationToken::new()),
        )
        .await
        .expect("client full history replay over HTTP");
    let mut completed = false;
    while let Some(event) = replay.next().await {
        completed |= event
            .expect("full history HTTP response")
            .wire_event()
            .is_some_and(|wire| wire.event_type() == Some("response.completed"));
    }
    assert!(completed);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let sent = captured_request_body(&requests[1]);
    assert_eq!(sent["input"], body["input"]);
    assert_eq!(sent["tools"], body["tools"]);
    assert!(sent.get("previous_response_id").is_none());
    upstream.await.unwrap();
}

#[tokio::test]
async fn fallback_attempt_transport_forces_http_sse_for_a_websocket_request() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_http_sse_exhausted").await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(CAPTURE_COMPLETED_SSE),
        )
        .expect(1)
        .mount(&server)
        .await;

    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", generate_operation()),
            fallback_transport_context("req_fallback_transport_http"),
        )
        .await
        .expect("prepare fallback HTTP stream");
    while let Some(event) = stream.next().await {
        event.expect("fallback HTTP response");
    }
}

#[tokio::test]
async fn downstream_websocket_new_chain_should_override_session_and_attempt_http_fallback() {
    const SESSION_ID: &str = "downstream-required-session";

    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_http_sse_exhausted").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut opening, _) = listener.accept().await.unwrap();
        let request = capture_http_request(&mut opening).await;
        assert!(String::from_utf8_lossy(&request).starts_with("GET /codex/responses"));
        opening
            .write_all(
                b"HTTP/1.1 426 Upgrade Required\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();

        let (stream, _) = listener.accept().await.unwrap();
        let mut websocket = accept_codex_test_websocket(stream).await;
        for id in ["resp_required_session", "resp_required_attempt"] {
            let request = websocket.next().await.unwrap().unwrap();
            let payload: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
            assert_eq!(payload["store"], false);
            websocket
                .send(Message::Text(
                    json!({
                        "type": "response.completed",
                        "response": {
                            "id": id,
                            "model": "gpt-5.4",
                            "status": "completed",
                            "store": false,
                            "output": [],
                            "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
        }
    });
    let provider = provider_with_base_url(&store, base_url);
    let mut seed = Arc::clone(&provider)
        .execute(
            planned_request(
                "openai",
                Operation::Generate(generate_with_session_context(SESSION_ID, None, None)),
            ),
            context("req_disable_optional_websocket", CancellationToken::new()),
        )
        .await
        .unwrap();
    let error = loop {
        match seed.next().await {
            Some(Ok(_)) => {}
            Some(Err(error)) => break error,
            None => panic!("426 opening must enable session HTTP fallback"),
        }
    };
    assert_eq!(
        error.pre_delivery_retry(),
        Some(PreDeliveryRetry::SameAccountTransportFallback)
    );
    drop(seed);

    for attempt in [
        context("req_required_session", CancellationToken::new()),
        fallback_transport_context("req_required_attempt"),
    ] {
        let payload = ProtocolPayload::json_object(
            "openai",
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                ("input".to_owned(), json!("hello")),
                ("store".to_owned(), json!(false)),
                ("session_id".to_owned(), json!(SESSION_ID)),
            ]),
        )
        .unwrap()
        .with_context(Map::from_iter([(
            "downstream_websocket_connection_id".to_owned(),
            json!("ws_required_session"),
        )]));
        let request = GenerateRequest::from_protocol_payload(payload).with_provider_session_state(
            ProviderSessionState::new(
                "openai",
                Map::from_iter([
                    ("account_id".to_owned(), json!("acct_http_sse_exhausted")),
                    ("conversation_id".to_owned(), json!(SESSION_ID)),
                    ("continuation_scope".to_owned(), json!("persisted")),
                ]),
            )
            .unwrap(),
        );
        let mut stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", Operation::Generate(request)),
                attempt,
            )
            .await
            .unwrap();
        assert_eq!(stream.metadata().transport().as_str(), "websocket");
        let mut session = None;
        while let Some(event) = stream.next().await {
            let event = event.expect("required WebSocket response");
            if let Some(update) = event.session_update() {
                session = Some(update.clone());
            }
        }
        assert_eq!(
            session.unwrap().payload().get("continuation_scope"),
            Some(&json!("connection_local"))
        );
    }
    server.await.unwrap();
}

#[tokio::test]
async fn websocket_opening_account_rejection_keeps_replay_safe_without_transport_retry() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_ws_quota_a").await;
    create_account(&store, "acct_ws_quota_b").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut opening, _) = listener.accept().await.unwrap();
        let request = capture_http_request(&mut opening).await;
        assert!(String::from_utf8_lossy(&request).starts_with("GET /codex/responses"));
        // 额度耗尽拒绝通常携带小时级的 retry-after；同账号重试注定再次命中
        let body = r#"{"error":{"message":"You have reached your usage limit.","type":"rate_limit_error"}}"#;
        opening
            .write_all(
                format!(
                    "HTTP/1.1 429 Too Many Requests\r\nretry-after: 129600\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });

    let provider = provider_with_base_url(&store, base_url);
    let mut stream = provider
        .execute(
            planned_request("openai", generate_operation()),
            context("req_ws_quota_rotation", CancellationToken::new()),
        )
        .await
        .expect("prepare quota-rejected stream");
    let error = loop {
        match stream.next().await {
            Some(Ok(_)) => {}
            Some(Err(error)) => break error,
            None => panic!("quota rejection must surface as a terminal error"),
        }
    };
    server.await.expect("upstream server");

    assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
    assert_eq!(error.upstream_status(), Some(429));
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert!(
        error.replay_is_safe(),
        "before-payload rejection is replay safe"
    );
    // 回放安全的账号级拒绝必须把换号决策留给 Core，不得钉死同账号传输重试
    assert_eq!(error.pre_delivery_retry(), None);
}

#[tokio::test]
async fn websocket_turn_state_metadata_is_exposed_through_response_observation() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_websocket_turn_state").await;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind WebSocket listener");
    let base_url = format!(
        "http://{}",
        listener.local_addr().expect("listener address")
    );
    let server = tokio::spawn(async move {
        let (stream, _) = listener
            .accept()
            .await
            .expect("accept WebSocket connection");
        let mut websocket = accept_codex_test_websocket(stream).await;
        let _request = websocket
            .next()
            .await
            .expect("WebSocket request")
            .expect("valid WebSocket request");
        websocket
            .send(Message::Text(
                json!({
                    "type": "response.metadata",
                    "headers": {
                        "x-codex-turn-state": ["turn-state-from-websocket"]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("send response metadata");
        websocket
            .send(Message::Text(
                json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_websocket_turn_state",
                        "model": "gpt-5.4",
                        "status": "completed",
                        "output": [],
                        "usage": {
                            "input_tokens": 1,
                            "output_tokens": 1,
                            "total_tokens": 2
                        }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("send completed response");
        websocket.close(None).await.expect("close WebSocket");
    });

    let mut stream = provider_with_base_url(&store, base_url)
        .execute(
            planned_request("openai", generate_operation()),
            context("req_websocket_turn_state", CancellationToken::new()),
        )
        .await
        .expect("prepare WebSocket provider stream");
    let mut observed_turn_state = false;
    while let Some(event) = stream.next().await {
        let event = event.expect("provider event");
        if let Some(observation) = event.response_observation() {
            observed_turn_state |= observation.client_headers().iter().any(|header| {
                header.name().eq_ignore_ascii_case("x-codex-turn-state")
                    && header.value().as_ref() == b"turn-state-from-websocket"
            });
        }
        if event
            .canonical_facts()
            .iter()
            .any(|event| matches!(event, GatewayEvent::Completed(_)))
        {
            break;
        }
    }
    server.await.expect("WebSocket server");

    assert!(observed_turn_state);
}

#[tokio::test]
async fn websocket_metadata_close_requests_bounded_retry_without_claiming_replay_safety() {
    const ACCOUNT_ID: &str = "acct_websocket_metadata_close";
    const TURN_STATE: &str = "turn-state-before-close";

    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, ACCOUNT_ID).await;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind WebSocket listener");
    let base_url = format!(
        "http://{}",
        listener.local_addr().expect("listener address")
    );
    let server = tokio::spawn(async move {
        let (stream, _) = listener
            .accept()
            .await
            .expect("accept WebSocket connection");
        let mut websocket = accept_codex_test_websocket(stream).await;
        let _request = websocket
            .next()
            .await
            .expect("WebSocket request")
            .expect("valid WebSocket request");
        websocket
            .send(Message::Text(
                json!({
                    "type": "codex.response.metadata",
                    "headers": {"x-codex-turn-state": TURN_STATE}
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("send response metadata");
        websocket
            .close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: "".into(),
            }))
            .await
            .expect("close before terminal response");
    });

    let operation = Operation::Generate(generate_with_persisted_session_context(
        ACCOUNT_ID,
        "conversation-metadata-close",
        "session-metadata-close",
        "turn-metadata-close",
    ));
    let mut stream = provider_with_base_url(&store, base_url)
        .execute(
            planned_request("openai", operation),
            context("req_websocket_metadata_close", CancellationToken::new()),
        )
        .await
        .expect("prepare WebSocket provider stream");
    let mut observed_turn_state = false;
    let mut session_update = None;
    let error = loop {
        match stream.next().await {
            Some(Ok(event)) => {
                if let Some(observation) = event.response_observation() {
                    observed_turn_state |= observation.client_headers().iter().any(|header| {
                        header.name().eq_ignore_ascii_case("x-codex-turn-state")
                            && header.value().as_ref() == TURN_STATE.as_bytes()
                    });
                }
                if let Some(update) = event.session_update() {
                    session_update = Some(update.clone());
                }
            }
            Some(Err(error)) => break error,
            None => panic!("metadata close must surface a provider error"),
        }
    };
    server.await.expect("WebSocket server");

    assert!(observed_turn_state);
    assert!(session_update.is_none());
    assert_eq!(error.send_state(), UpstreamSendState::Ambiguous);
    assert!(!error.replay_is_safe());
    assert!(
        matches!(error.pre_delivery_retry(), Some(PreDeliveryRetry::SameAccountTransportRetry { retry_index, .. }) if retry_index.get() == 1)
    );
    assert!(error.upstream_code().is_none());
    let close: Value = serde_json::from_str(error.raw_upstream_error().unwrap().as_str()).unwrap();
    assert_eq!(close["type"], "websocket.close");
    assert_eq!(close["code"], 1000);
    assert_eq!(
        error.diagnostic().map(|diagnostic| diagnostic.as_str()),
        Some(
            "OpenAI WebSocket closed before a terminal response (close code 1000); last event type: codex.response.metadata"
        )
    );
}

#[tokio::test]
async fn general_quota_settings_filter_new_requests_until_every_window_recovers() {
    let store = Arc::new(MemoryAccountStore::default());
    let limited = "acct_provider_contract";
    let backup = "acct_scope_new";
    create_account(&store, limited).await;
    create_account(&store, backup).await;
    store.set_quota_settings(
        limited,
        serde_json::from_value(
            json!({"codex:18000s": {"limitPercent": 99, "warmup": null}, "codex:604800s": {"limitPercent": 95, "warmup": null}}),
        )
        .unwrap(),
    );
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(CAPTURE_COMPLETED_SSE),
        )
        .mount(&server)
        .await;
    let leases = Arc::new(TestLeaseCoordinator::default());
    let (provider, quota) = provider_and_quota_with_affinity_and_base_url_and_leases(
        &store,
        Arc::new(MemorySessionAffinity::default()),
        server.uri(),
        leases.clone(),
        0,
    );
    for (index, (short, weekly, blocked)) in
        [(99.0, 96.0, true), (0.0, 95.0, true), (98.99, 94.99, false)]
            .into_iter()
            .enumerate()
    {
        let account = store.account(limited).unwrap();
        let usage = Mock::given(method("GET"))
            .and(path("/api/codex/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "rate_limit": {"primary_window":{"limit_window_seconds":18000,"used_percent":short},"secondary_window":{"limit_window_seconds":604800,"used_percent":weekly}},
                "code_review_rate_limit":{"primary_window":{"limit_window_seconds":18000,"used_percent":100}}
            })))
            .mount_as_scoped(&server).await;
        quota.refresh_account(account.id()).await.unwrap();
        drop(usage);
        let request = planned_request("openai", http_generate_operation());
        let pinned = pinned_continuation_context(
            &format!("req_pin_{index}"),
            limited,
            "client-previous",
            "upstream-previous",
            1,
            ContinuationAttempt::Native,
        );
        let before = leases.requests.lock().unwrap().len();
        let result = provider.clone().execute(request, pinned).await;
        if blocked {
            let Err(error) = result else {
                panic!("a paused owner cannot serve native continuation")
            };
            assert_eq!(error.send_state(), UpstreamSendState::NotSent);
            assert_eq!(leases.requests.lock().unwrap().len(), before);
            drop(
                provider
                    .clone()
                    .execute(
                        planned_request("openai", http_generate_operation()),
                        context(&format!("req_fallback_{index}"), CancellationToken::new()),
                    )
                    .await
                    .unwrap(),
            );
            assert_eq!(
                leases
                    .requests
                    .lock()
                    .unwrap()
                    .last()
                    .unwrap()
                    .account_id()
                    .as_str(),
                backup
            );
        } else {
            drop(
                result.expect(
                    "recovered general quota can serve the owner despite a full named bucket",
                ),
            );
            assert_eq!(
                leases
                    .requests
                    .lock()
                    .unwrap()
                    .last()
                    .unwrap()
                    .account_id()
                    .as_str(),
                limited
            );
        }
    }
}

#[tokio::test]
async fn disabled_account_is_excluded_from_normal_scheduling() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account_with_enabled(&store, "acct_disabled_scheduling", false).await;

    let result = provider(&store)
        .execute(
            planned_request("openai", generate_operation()),
            context("req_disabled_scheduling", CancellationToken::new()),
        )
        .await;
    let Err(error) = result else {
        panic!("disabled account must not be scheduled normally")
    };

    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
}

#[tokio::test]
async fn opaque_provider_options_do_not_change_openai_account_selection() {
    let store = Arc::new(MemoryAccountStore::default());
    let payload = ProtocolPayload::json_object(
        "openai",
        Map::from_iter([
            ("model".to_owned(), json!("gpt-5.4")),
            ("input".to_owned(), json!("hello")),
            (
                "provider_options".to_owned(),
                json!({"providers": {"openai": {"transport": "unsupported"}}}),
            ),
        ]),
    )
    .expect("OpenAI payload");
    let generation = GenerateRequest::from_protocol_payload(payload);
    let result = provider(&store)
        .execute(
            planned_request("openai", Operation::Generate(generation)),
            context("req_bad_transport", CancellationToken::new()),
        )
        .await;
    let Err(error) = result else {
        panic!("missing account must fail")
    };

    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
}

#[tokio::test]
async fn runtime_routing_headers_override_request_identity_and_clear_when_unset() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(CAPTURE_COMPLETED_SSE, "text/event-stream"),
        )
        .expect(2)
        .mount(&server)
        .await;
    let provider = provider_with_base_url(&store, server.uri());
    let selection = OpaqueProviderData::new(
        json!({
            "client":"cli", "platform":"linux", "versionMode":"fixed", "codexVersion":"1.0.0"
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    let profile = provider.resolve_request_profile(&selection).unwrap();
    let mut stale_profile = profile.expose_to_provider().clone();
    stale_profile.insert("residency".into(), json!("stale-region"));
    for (index, profile) in [None, Some(OpaqueProviderData::new(stale_profile))]
        .into_iter()
        .enumerate()
    {
        let settings = if index == 0 {
            gateway_core::settings::OpenAiRequestSettings {
                residency: Some("us".to_owned()),
                account_routing_override: Some("us_cr".to_owned()),
                ..Default::default()
            }
        } else {
            gateway_core::settings::OpenAiRequestSettings {
                residency: None,
                account_routing_override: None,
                ..Default::default()
            }
        };
        let context = AttemptContext::new(
            RequestAttemptContext::new(
                ModelRequestId::new(format!("req_routing_{index}")).unwrap(),
                ClientApiKeyId::new("key_routing").unwrap(),
            )
            .with_openai_request_settings(settings)
            .with_request_profile(profile),
            NonZeroU32::new(1).unwrap(),
            SystemTime::now() + Duration::from_secs(30),
            account_policy(),
            AccountAttemptContext::new(
                BTreeSet::new(),
                Some(ProviderAccountId::new("acct_provider_contract").unwrap()),
                None,
            )
            .with_account_scope(contract_account_scope()),
            None,
            CancellationToken::new(),
        );
        let payload = ProtocolPayload::json_object(
            "openai",
            json!({"model":"gpt-5.4","input":"hello"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap()
        .with_context(Map::from_iter([("use_websocket".into(), json!(false))]));
        let mut stream = Arc::clone(&provider)
            .execute(
                planned_request(
                    "openai",
                    Operation::Generate(GenerateRequest::from_protocol_payload(payload)),
                ),
                context,
            )
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests[0].headers["x-openai-internal-codex-residency"],
        "us"
    );
    assert_eq!(
        requests[0].headers["x-openai-account-routing-override"],
        "us_cr"
    );
    assert!(
        !requests[1]
            .headers
            .contains_key("x-openai-internal-codex-residency")
    );
    assert!(
        !requests[1]
            .headers
            .contains_key("x-openai-account-routing-override")
    );
}

const KEY_INSTALLATION_SEED: &str = "3b11bc82-c666-417d-b9ff-2a34fd040385";

#[tokio::test]
async fn installation_seed_changes_preserve_client_account_cache_identity() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_scope_same").await;
    create_account(&store, "acct_scope_new").await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(CAPTURE_COMPLETED_SSE),
        )
        .expect(9)
        .mount(&server)
        .await;
    let mut provider = provider_with_base_url(&store, server.uri());
    let other_seed = "a3146f84-64b3-4759-9cf1-a8a001448930";
    for (index, (key, account, seed, version)) in [
        ("key_a", "acct_scope_same", None, "1.0.0"),
        (
            "key_a",
            "acct_scope_same",
            Some(KEY_INSTALLATION_SEED),
            "1.0.0",
        ),
        (
            "key_a",
            "acct_scope_new",
            Some(KEY_INSTALLATION_SEED),
            "1.0.0",
        ),
        (
            "key_b",
            "acct_scope_same",
            Some(KEY_INSTALLATION_SEED),
            "1.0.0",
        ),
        (
            "key_b",
            "acct_scope_new",
            Some(KEY_INSTALLATION_SEED),
            "1.0.0",
        ),
        (
            "key_a",
            "acct_scope_same",
            Some(KEY_INSTALLATION_SEED),
            "2.0.0",
        ),
        ("key_a", "acct_scope_same", Some(other_seed), "1.0.0"),
        ("key_a", "acct_scope_same", None, "1.0.0"),
        (
            "key_a",
            "acct_scope_same",
            Some(KEY_INSTALLATION_SEED),
            "1.0.0",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        if index == 8 {
            provider = provider_with_base_url(&store, server.uri());
        }
        let configuration = OpaqueProviderData::new(json!({
            "client": "cli", "platform": "linux", "versionMode": "fixed", "codexVersion": version,
            "installationSeed": seed
        }).as_object().unwrap().clone());
        let profile = provider.resolve_request_profile(&configuration).unwrap();
        let payload = ProtocolPayload::json_object(
            "openai",
            json!({"model":"gpt-5.4","input":"hello","prompt_cache_key":"same-cache-key"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap()
        .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))]));
        let context = AttemptContext::new(
            RequestAttemptContext::new(
                ModelRequestId::new(format!("req_seed_{index}")).unwrap(),
                ClientApiKeyId::new(key).unwrap(),
            )
            .with_request_location(Some(global_request_location()))
            .with_request_profile(Some(profile)),
            NonZeroU32::new(1).unwrap(),
            SystemTime::now() + Duration::from_secs(30),
            account_policy(),
            AccountAttemptContext::new(
                BTreeSet::new(),
                Some(ProviderAccountId::new(account).unwrap()),
                None,
            )
            .with_account_scope(contract_account_scope()),
            None,
            CancellationToken::new(),
        );
        let mut stream = Arc::clone(&provider)
            .execute(
                planned_request(
                    "openai",
                    Operation::Generate(GenerateRequest::from_protocol_payload(payload)),
                ),
                context,
            )
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    }
    let requests = server.received_requests().await.unwrap();
    let bodies: Vec<_> = requests.iter().map(captured_request_body).collect();
    let ids: Vec<_> = requests
        .iter()
        .zip(&bodies)
        .map(|(request, body)| {
            let id = body["client_metadata"]["x-codex-installation-id"]
                .as_str()
                .unwrap();
            assert_eq!(request.headers["x-codex-installation-id"], id);
            assert!(uuid::Uuid::parse_str(id).is_ok());
            assert_ne!(id, KEY_INSTALLATION_SEED);
            assert_ne!(id, other_seed);
            assert!(!String::from_utf8_lossy(&request.body).contains(KEY_INSTALLATION_SEED));
            id
        })
        .collect();
    assert_eq!(ids[0], ids[7]);
    assert_eq!(ids[1], ids[5]);
    assert_eq!(ids[1], ids[8]);
    assert_eq!(
        [ids[0], ids[1], ids[2], ids[3], ids[4], ids[6]]
            .into_iter()
            .collect::<BTreeSet<_>>()
            .len(),
        6
    );
    for index in [1, 5, 6, 7, 8] {
        assert_eq!(
            bodies[0]["prompt_cache_key"],
            bodies[index]["prompt_cache_key"]
        );
    }
    assert_ne!(bodies[0]["prompt_cache_key"], bodies[2]["prompt_cache_key"]);
    assert_ne!(bodies[3]["prompt_cache_key"], bodies[4]["prompt_cache_key"]);
    assert_ne!(bodies[0]["prompt_cache_key"], bodies[3]["prompt_cache_key"]);
}

#[tokio::test]
async fn http_account_scoping_matches_installation_header_and_metadata() {
    for owner in ["acct_scope_same", "acct_scope_old"] {
        let raw = r#"{"installation_id":"client-installation","future":true}"#;
        let request = capture_scoped_http_request(
            "req_installation_http",
            "acct_scope_same",
            owner,
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                ("input".to_owned(), json!("hello")),
                ("installation_id".to_owned(), json!("client-installation")),
                (
                    "client_metadata".to_owned(),
                    json!({
                        "x-codex-installation-id": "client-installation",
                        "x-codex-turn-metadata": raw
                    }),
                ),
            ]),
            Map::from_iter([
                ("turn_metadata".to_owned(), json!(raw)),
                (
                    "opaque_request_headers".to_owned(),
                    json!([
                        [
                            "x-codex-installation-id",
                            STANDARD.encode(b"client-installation")
                        ],
                        ["x-codex-turn-metadata", STANDARD.encode(raw)]
                    ]),
                ),
            ]),
        )
        .await;
        let body = captured_request_body(&request);
        let installation_id = body["client_metadata"]["x-codex-installation-id"]
            .as_str()
            .expect("account installation ID");
        assert_ne!(installation_id, "client-installation");
        assert!(uuid::Uuid::parse_str(installation_id).is_ok());
        assert_eq!(body["installation_id"], installation_id);
        assert_eq!(
            captured_header_values(&request, "x-codex-installation-id"),
            [installation_id.as_bytes()]
        );
        let headers = captured_header_values(&request, "x-codex-turn-metadata");
        assert_eq!(headers.len(), 1);
        for encoded in [
            std::str::from_utf8(&headers[0]).expect("header metadata"),
            body["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .expect("body metadata"),
        ] {
            assert_eq!(
                serde_json::from_str::<Value>(encoded).expect("turn metadata JSON"),
                json!({"installation_id": installation_id, "future": true}),
            );
        }
    }
}

#[tokio::test]
async fn websocket_account_scoping_matches_installation_header_and_metadata() {
    for owner in ["acct_scope_same", "acct_scope_old"] {
        let raw = r#"{"installation_id":"client-installation","future":true}"#;
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_scope_same").await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let base_url = format!("http://{}", listener.local_addr().expect("address"));
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept websocket");
            let mut received_headers = None;
            let mut socket =
                crate::transport::accept_codex_test_websocket_with(socket, |request, _| {
                    received_headers = Some(request.headers().clone());
                })
                .await;
            let message = socket.next().await.expect("request").expect("valid frame");
            let body: Value = serde_json::from_str(message.to_text().expect("text")).expect("JSON");
            socket
                .send(Message::Text(
                    json!({
                        "type": "response.completed",
                        "response": {"id": "resp_installation", "model": "gpt-5.4", "status": "completed", "output": []}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .expect("complete response");
            (received_headers.expect("opening headers"), body)
        });
        let payload = ProtocolPayload::json_object(
            "openai",
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                ("input".to_owned(), json!("hello")),
                ("installation_id".to_owned(), json!("client-installation")),
                (
                    "client_metadata".to_owned(),
                    json!({
                        "x-codex-installation-id": "client-installation",
                        "x-codex-turn-metadata": raw
                    }),
                ),
            ]),
        )
        .expect("payload")
        .with_context(Map::from_iter([
            ("turn_metadata".to_owned(), json!(raw)),
            (
                "opaque_request_headers".to_owned(),
                json!([
                    [
                        "x-codex-installation-id",
                        STANDARD.encode(b"client-installation")
                    ],
                    ["x-codex-turn-metadata", STANDARD.encode(raw)]
                ]),
            ),
        ]));
        let provider = provider_with_base_url(&store, base_url);
        let configuration = OpaqueProviderData::new(json!({
            "mode": "custom", "userAgent": "codex-tui/1.0.0", "installationSeed": KEY_INSTALLATION_SEED
        }).as_object().unwrap().clone());
        let profile = provider.resolve_request_profile(&configuration).unwrap();
        let mut stream = provider
            .execute(
                planned_request(
                    "openai",
                    Operation::Generate(GenerateRequest::from_protocol_payload(payload)),
                ),
                context_with_request_settings(
                    "req_installation_ws",
                    owner,
                    Some(global_request_location()),
                    Some(profile),
                    Default::default(),
                ),
            )
            .await
            .expect("provider stream");
        while let Some(event) = stream.next().await {
            event.expect("successful websocket response");
        }
        let (header, body) = server.await.expect("server");
        let installation_id = body["client_metadata"]["x-codex-installation-id"]
            .as_str()
            .expect("account installation ID");
        assert_ne!(installation_id, KEY_INSTALLATION_SEED);
        assert!(uuid::Uuid::parse_str(installation_id).is_ok());
        assert_eq!(body["installation_id"], installation_id);
        assert_eq!(header["x-codex-installation-id"], installation_id);
        for encoded in [
            header["x-codex-turn-metadata"]
                .to_str()
                .expect("header metadata"),
            body["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .expect("body metadata"),
        ] {
            assert_eq!(
                serde_json::from_str::<Value>(encoded).expect("turn metadata JSON"),
                json!({"installation_id": installation_id, "future": true}),
            );
        }
    }
}

#[tokio::test]
async fn same_account_scope_preserves_future_protocol_shapes() {
    let request = capture_scoped_http_request(
        "req_scope_same",
        "acct_scope_same",
        "acct_scope_same",
        json!({
            "model": "gpt-5.4",
            "input": "hello",
            "authorization": "client-extension-value",
            "installation_id": "client-installation",
            "turnState": {"future": true},
            "turnMetadata": ["future", "shape"],
            "x-codex-turn-state": 17,
            "x-codex-turn-metadata": false,
            "client_metadata": {
                "token": "client-metadata-extension",
                "x-codex-turn-state": {"future": "metadata"},
                "x-codex-turn-metadata": [1, 2, 3],
                "turnMetadata": {"opaque": true}
            }
        })
        .as_object()
        .expect("request object")
        .clone(),
        Map::new(),
    )
    .await;
    let body: serde_json::Value = captured_request_body(&request);

    assert_eq!(
        body.get("authorization"),
        Some(&json!("client-extension-value"))
    );
    assert_eq!(body.get("turnState"), Some(&json!({"future": true})));
    assert_eq!(body.get("turnMetadata"), Some(&json!(["future", "shape"])));
    assert_eq!(body.get("x-codex-turn-state"), Some(&json!(17)));
    assert_eq!(body.get("x-codex-turn-metadata"), Some(&json!(false)));
    assert_eq!(
        body.pointer("/client_metadata/token"),
        Some(&json!("client-metadata-extension"))
    );
    assert_eq!(
        body.pointer("/client_metadata/x-codex-turn-state"),
        Some(&json!({"future": "metadata"}))
    );
    assert_ne!(
        body.get("installation_id"),
        Some(&json!("client-installation"))
    );
    assert_eq!(
        body.get("installation_id"),
        body.pointer("/client_metadata/x-codex-installation-id")
    );
    assert!(body.pointer("/client_metadata/installation_id").is_none());
    assert_eq!(
        request.headers["x-codex-installation-id"],
        body["installation_id"].as_str().unwrap()
    );
}

#[tokio::test]
async fn cross_account_scope_removes_only_account_bound_body_fields() {
    let request = capture_scoped_http_request(
        "req_scope_switch",
        "acct_scope_new",
        "acct_scope_old",
        json!({
            "model": "gpt-5.4",
            "input": "hello",
            "authorization": "client-extension-value",
            "conversation": "upstream-account-handle",
            "conversation_id": "client-correlation",
            "session_id": "client-session",
            "x-client-request-id": "client-correlation",
            "installation_id": "client-installation",
            "client_metadata": ["future", "shape"],
            "future_field": {"keep": true}
        })
        .as_object()
        .expect("request object")
        .clone(),
        Map::new(),
    )
    .await;
    let body: serde_json::Value = captured_request_body(&request);

    assert!(body.get("authorization").is_none());
    assert!(body.get("conversation").is_none());
    assert_scoped_id(
        body["conversation_id"].as_str().unwrap(),
        "client-correlation",
    );
    assert_eq!(body["x-client-request-id"], body["conversation_id"]);
    assert_eq!(
        request.headers["x-client-request-id"],
        body["conversation_id"].as_str().unwrap()
    );
    assert_eq!(
        body.get("client_metadata"),
        Some(&json!(["future", "shape"]))
    );
    assert_eq!(body.get("future_field"), Some(&json!({"keep": true})));
    assert_ne!(
        body.get("installation_id"),
        Some(&json!("client-installation"))
    );
}

#[tokio::test]
async fn cross_account_full_replay_only_omits_unreferenced_encrypted_reasoning() {
    let transcript = json!([
        {
            "type": "reasoning",
            "id": "reasoning-item-id",
            "encrypted_content": "reasoning-ciphertext",
            "summary": []
        },
        {"type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text":"plain"}]},
        {"type":"reasoning","summary":[],"encrypted_content":""},
        {"type":"reasoning","id":"rs_linked","summary":[],"encrypted_content":"linked"},
        {"type":"item_reference","id":"rs_linked"},
        {"type":"reasoning","id":"rs_implicit","summary":[],"encrypted_content":"linked"},
        {"id":"rs_implicit"},
        {
            "type": "compaction",
            "id": "compaction-item-id",
            "encrypted_content": "compaction-ciphertext"
        },
        {
            "type": "agent_message",
            "id": "agent-message-id",
            "content": [
                {"type": "output_text", "text": "visible"},
                {"type": "encrypted_content", "encrypted_content": "nested-ciphertext"}
            ]
        },
        {
            "type": "function_call",
            "id": "function-call-id",
            "call_id": "call-id",
            "name": "tool",
            "arguments": "{}",
            "encrypted_function_args": "function-args-ciphertext"
        }
    ]);
    let request = capture_scoped_http_request(
        "req_scope_transcript",
        "acct_scope_new",
        "acct_scope_old",
        Map::from_iter([
            ("model".to_owned(), json!("gpt-5.4")),
            ("input".to_owned(), transcript.clone()),
        ]),
        Map::new(),
    )
    .await;
    let body: Value = captured_request_body(&request);

    assert_eq!(
        body["input"].as_array().unwrap(),
        &transcript.as_array().unwrap()[1..]
    );
}

#[tokio::test]
async fn cross_account_scope_sanitizes_only_known_turn_metadata_fields() {
    let request = capture_scoped_http_request(
        "req_scope_metadata",
        "acct_metadata_new",
        "acct_metadata_old",
        json!({
            "model": "gpt-5.4",
            "input": "hello",
            "turnMetadata": r#"{"account_id":"old-account","future":{"keep":true}}"#,
            "turn_metadata": "future-opaque-shape",
            "x-codex-turn-metadata": r#"{"conversation":"old-conversation","safe":17}"#
        })
        .as_object()
        .expect("request object")
        .clone(),
        Map::new(),
    )
    .await;
    let body: serde_json::Value = captured_request_body(&request);
    let turn_metadata = body
        .get("turnMetadata")
        .and_then(serde_json::Value::as_str)
        .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok())
        .expect("sanitized turnMetadata");
    let codex_turn_metadata = body
        .get("x-codex-turn-metadata")
        .and_then(serde_json::Value::as_str)
        .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok())
        .expect("sanitized x-codex-turn-metadata");

    assert_eq!(turn_metadata, json!({"future": {"keep": true}}));
    assert_eq!(codex_turn_metadata, json!({"safe": 17}));
    assert_eq!(
        body.get("turn_metadata"),
        Some(&json!("future-opaque-shape"))
    );
}

#[tokio::test]
async fn websocket_account_scoping_preserves_ascii_turn_metadata_and_unicode_input() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_scope_same").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let base_url = format!("http://{}", listener.local_addr().expect("address"));
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.expect("accept websocket");
        let mut socket = accept_codex_test_websocket(socket).await;
        let message = socket.next().await.expect("request").expect("valid frame");
        let body: Value = serde_json::from_str(message.to_text().expect("text")).expect("JSON");
        socket.send(Message::Text(json!({
            "type": "response.completed",
            "response": {"id": "resp_ascii_metadata", "model": "gpt-5.4", "status": "completed", "output": []}
        }).to_string().into())).await.expect("complete response");
        body
    });
    // 官方 Codex 在工作区包含 Unicode 时也保持内嵌 turn metadata 为 ASCII
    let raw = r#"{"installation_id":"client-installation","workspaces":{"C:\\Users\\\u9879\u76ee\\\ud83d\ude80":{"label":"caf\u00e9","literal":"\\u4e2d","quoted":"\"line\n"}}}"#;
    let input = json!([{"role": "user", "content": "中文正文 🚀"}]);
    let payload = ProtocolPayload::json_object(
        "openai",
        Map::from_iter([
            ("model".to_owned(), json!("gpt-5.4")),
            ("input".to_owned(), input.clone()),
            (
                "client_metadata".to_owned(),
                json!({
                    "x-codex-turn-metadata": raw,
                    "x-codex-installation-id": "client-installation",
                    "installation_id": "client-legacy-installation",
                    "installationId": "client-camel-installation"
                }),
            ),
        ]),
    )
    .expect("payload")
    .with_context(Map::from_iter([("turn_metadata".to_owned(), json!(raw))]));
    let mut stream = provider_with_base_url(&store, base_url)
        .execute(
            planned_request(
                "openai",
                Operation::Generate(GenerateRequest::from_protocol_payload(payload)),
            ),
            context_with_state_owner("req_ascii_metadata", "acct_scope_same"),
        )
        .await
        .expect("provider stream");
    while let Some(event) = stream.next().await {
        event.expect("successful websocket response");
    }
    let body = server.await.expect("server");
    let installation_id = body["client_metadata"]["x-codex-installation-id"]
        .as_str()
        .expect("account installation ID");
    assert_ne!(installation_id, "client-installation");
    for alias in ["installation_id", "installationId"] {
        assert_eq!(body["client_metadata"][alias], installation_id);
    }
    let encoded = body
        .pointer("/client_metadata/x-codex-turn-metadata")
        .and_then(Value::as_str)
        .expect("turn metadata");
    assert!(encoded.is_ascii(), "embedded header JSON must remain ASCII");
    let mut expected: Value = serde_json::from_str(raw).expect("original metadata");
    expected["installation_id"] = json!(installation_id);
    assert_eq!(
        serde_json::from_str::<Value>(encoded).expect("metadata JSON"),
        expected
    );
    assert_eq!(body["input"], input);
}

#[tokio::test]
async fn http_account_scoping_keeps_unicode_metadata_ascii_in_headers_and_body() {
    for owner in ["acct_scope_same", "acct_scope_old"] {
        let raw = r#"{"installation_id":"client-installation","workspaces":{"/tmp/\u4e2d\u6587/\ud83d\ude80":{"label":"caf\u00e9"}}}"#;
        let request = capture_scoped_http_request(
            "req_ascii_http",
            "acct_scope_same",
            owner,
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                ("input".to_owned(), json!("中文正文 🚀")),
                ("turnMetadata".to_owned(), json!(raw)),
                (
                    "client_metadata".to_owned(),
                    json!({"x-codex-turn-metadata": raw}),
                ),
            ]),
            Map::from_iter([("turn_metadata".to_owned(), json!(raw))]),
        )
        .await;
        let body = captured_request_body(&request);
        let installation_id = body["client_metadata"]["x-codex-installation-id"]
            .as_str()
            .expect("account installation ID");
        assert_ne!(installation_id, "client-installation");
        assert!(body.pointer("/client_metadata/installation_id").is_none());
        assert!(body.pointer("/client_metadata/installationId").is_none());
        let headers = captured_header_values(&request, "x-codex-turn-metadata");
        assert_eq!(headers.len(), 1);
        let mut expected: Value = serde_json::from_str(raw).expect("original metadata");
        expected["installation_id"] = json!(installation_id);
        for encoded in [
            std::str::from_utf8(&headers[0]).expect("UTF-8 header"),
            body["turnMetadata"].as_str().expect("body turn metadata"),
            body["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .expect("client metadata"),
        ] {
            assert!(encoded.is_ascii(), "scoped header JSON must remain ASCII");
            assert_eq!(
                serde_json::from_str::<Value>(encoded).expect("metadata JSON"),
                expected
            );
        }
    }
}

#[tokio::test]
async fn cross_account_continuation_should_require_client_replay_without_an_upstream_probe() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_scope_new").await;
    let server = MockServer::start().await;
    let generation = GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                (
                    "input".to_owned(),
                    json!([{"role": "user", "content": "delta"}]),
                ),
                (
                    "previous_response_id".to_owned(),
                    json!("client-previous-response"),
                ),
                ("authorization".to_owned(), json!("client-extension-secret")),
                (
                    "turnMetadata".to_owned(),
                    json!(r#"{"account_id":"acct_scope_old","safe":true}"#),
                ),
                (
                    "client_metadata".to_owned(),
                    json!({
                        "x-codex-turn-state": "old-account-turn-state",
                        "x-codex-turn-metadata": "old-account-turn-metadata",
                        "future": "keep"
                    }),
                ),
            ]),
        )
        .expect("OpenAI payload")
        .with_context(Map::from_iter([
            ("use_websocket".to_owned(), json!(false)),
            ("turn_id".to_owned(), json!("turn-probe")),
            ("turn_state".to_owned(), json!("old-account-turn-state")),
        ])),
    )
    .with_provider_session_state(
        ProviderSessionState::new(
            "openai",
            Map::from_iter([
                ("account_id".to_owned(), json!("acct_scope_old")),
                ("conversation_id".to_owned(), json!("conversation")),
                ("turn_state".to_owned(), json!("old-account-turn-state")),
                ("client_turn_id".to_owned(), json!("turn-probe")),
                ("continuation_scope".to_owned(), json!("persisted")),
            ]),
        )
        .expect("provider session state"),
    );
    let result = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", Operation::Generate(generation)),
            replay_any_context("req_cross_account_probe", "acct_scope_old"),
        )
        .await;
    let Err(error) = result else {
        panic!("cross-account continuation must require a full client replay");
    };
    let detail = error
        .client_visible_upstream_error()
        .expect("client replay error detail");
    let requests = server
        .received_requests()
        .await
        .expect("captured upstream requests");

    assert_eq!(
        (
            error.kind(),
            error.send_state(),
            error.continuation_failure(),
            detail.code(),
            detail.error_type(),
        ),
        (
            ProviderErrorKind::ContinuationRecoveryRequired,
            UpstreamSendState::NotSent,
            Some(ContinuationFailure::HistoryUnavailable),
            Some("previous_response_not_found"),
            Some("invalid_request_error"),
        )
    );
    assert!(requests.is_empty());
}

#[tokio::test]
async fn missing_affinity_continuation_should_require_client_replay_without_an_upstream_probe() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_unknown_continuation").await;
    let server = MockServer::start().await;
    let generation = GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                (
                    "input".to_owned(),
                    json!([{"role": "user", "content": "delta"}]),
                ),
                (
                    "previous_response_id".to_owned(),
                    json!("external-previous-response"),
                ),
            ]),
        )
        .expect("OpenAI payload")
        .with_context(Map::from_iter([
            ("use_websocket".to_owned(), json!(false)),
            ("session_id".to_owned(), json!("expired-affinity-session")),
        ])),
    );
    let result = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", Operation::Generate(generation)),
            external_continuation_context("req_unknown_continuation"),
        )
        .await;
    let Err(error) = result else {
        panic!("unowned continuation must require a full client replay");
    };
    let requests = server
        .received_requests()
        .await
        .expect("captured upstream requests");

    assert_eq!(
        error.kind(),
        ProviderErrorKind::ContinuationRecoveryRequired
    );
    assert_eq!(
        error
            .client_visible_upstream_error()
            .and_then(|detail| detail.code()),
        Some("previous_response_not_found")
    );
    assert!(requests.is_empty());
}

fn request_evidence<'a>(snapshot: &'a Value, stage: &str) -> &'a Value {
    &snapshot["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["stage"] == stage)
        .unwrap()["data"]
}

#[tokio::test]
async fn request_evidence_matches_each_stage_after_normalization() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(CAPTURE_COMPLETED_SSE, "text/event-stream"),
        )
        .mount(&server)
        .await;

    // 长文本和嵌套扩展仍须透传，诊断只从实际输入项提取计数
    let history = json!([
        {"role":"user", "content":"私有输入\n".repeat(32 * 1024),
         "extension":[{"nested":"中文/aGVsbG8=".repeat(16 * 1024)}, null, 9007199254740993_u64]},
        {"type":"message", "role":"assistant", "content":"answer",
         "prompt_cache_breakpoint":{"mode":"explicit"}},
        {"type":"function_call_output", "call_id":"test", "output":"private-output"},
    ]);
    for (input, messages) in [(json!("private-input"), 1), (json!([]), 0), (history, 2)] {
        let trace = gateway_core::diagnostics::TraceContext::new("req_evidence");
        let payload = ProtocolPayload::json_object(
            "openai",
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                ("input".to_owned(), input.clone()),
            ]),
        )
        .unwrap()
        .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))]));
        let request = RequestAttemptContext::new(
            ModelRequestId::new("req_evidence").unwrap(),
            ClientApiKeyId::new("key_openai_contract").unwrap(),
        )
        .with_trace(trace.clone());
        let mut stream = provider_with_base_url(&store, server.uri())
            .execute(
                planned_request(
                    "openai",
                    Operation::Generate(GenerateRequest::from_protocol_payload(payload)),
                ),
                context_for_request(request, CancellationToken::new()),
            )
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        let sent = captured_request_body(server.received_requests().await.unwrap().last().unwrap());
        let snapshot = trace.snapshot().unwrap();
        let before = &request_evidence(&snapshot, "provider.request.input")["input"];
        let after = &request_evidence(&snapshot, "provider.request.outbound")["input"];
        if input.is_string() {
            assert_eq!(
                before,
                &json!({"items":null, "messages":null, "reasoningItems":null, "firstReasoningIndex":null})
            );
            assert_eq!(sent["input"][0]["content"][0]["text"], input);
        } else {
            let mut expected = input;
            if let Some(message) = expected.get_mut(1) {
                message
                    .as_object_mut()
                    .unwrap()
                    .remove("prompt_cache_breakpoint");
            }
            assert_eq!(sent["input"], expected);
            assert_eq!(before, after);
        }
        assert_eq!(
            after,
            &json!({
                "items": sent["input"].as_array().unwrap().len(),
                "messages": messages, "reasoningItems":0, "firstReasoningIndex":null
            })
        );
    }

    // 换号只移除未引用的加密推理项，诊断分别记录处理前后的实际数量
    let mut switched_history = (0..50)
        .map(|index| json!({"role": "user", "content": format!("turn-{index}")}))
        .collect::<Vec<_>>();
    switched_history.insert(
        2,
        json!({
            "type": "reasoning",
            "id": "rs_unreferenced",
            "summary": [],
            "encrypted_content": "switched-ciphertext"
        }),
    );
    let switched_input = Value::Array(switched_history);
    let switched_trace = gateway_core::diagnostics::TraceContext::new("req_switched_evidence");
    let switched_payload = ProtocolPayload::json_object(
        "openai",
        Map::from_iter([
            ("model".to_owned(), json!("gpt-5.4")),
            ("input".to_owned(), switched_input.clone()),
        ]),
    )
    .unwrap()
    .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))]));
    let switched_owner = ProviderAccountStateOwner::new(
        ProviderKind::new("openai").unwrap(),
        ProviderAccountId::new("acct_previous_owner").unwrap(),
    );
    let switched_ctx = AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new("req_switched_evidence").unwrap(),
            ClientApiKeyId::new("key_openai_contract").unwrap(),
        )
        .with_trace(switched_trace.clone()),
        NonZeroU32::new(1).unwrap(),
        SystemTime::now() + Duration::from_secs(30),
        account_policy(),
        AccountAttemptContext::new(BTreeSet::new(), None, Some(switched_owner))
            .with_account_scope(contract_account_scope()),
        None,
        CancellationToken::new(),
    );
    let switched_operation =
        Operation::Generate(GenerateRequest::from_protocol_payload(switched_payload));
    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(planned_request("openai", switched_operation), switched_ctx)
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    let switched_sent =
        captured_request_body(server.received_requests().await.unwrap().last().unwrap());
    assert_eq!(switched_sent["input"].as_array().unwrap().len(), 50);
    let switched_snapshot = switched_trace.snapshot().unwrap();
    assert_eq!(
        request_evidence(&switched_snapshot, "provider.request.input")["input"],
        json!({"items":51,"messages":50,"reasoningItems":1,"firstReasoningIndex":2})
    );
    assert_eq!(
        request_evidence(&switched_snapshot, "provider.request.outbound")["input"],
        json!({"items":50,"messages":50,"reasoningItems":0,"firstReasoningIndex":null})
    );

    // 连接池增量续接裁掉历史前缀后，入站与出站阶段分别对应完整输入和增量尾部
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_base = format!("http://{}", listener.local_addr().unwrap());
    let ws_server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_codex_test_websocket(stream).await;
        let first_msg = socket.next().await.unwrap().unwrap();
        let first_frame: Value = serde_json::from_str(first_msg.to_text().unwrap()).unwrap();
        socket
            .send(Message::Text(
                json!({
                    "type": "response.completed",
                    "response": {"id": "resp_ws_turn_1", "model": "gpt-5.4", "status": "completed", "output": []}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        let second_msg = socket.next().await.unwrap().unwrap();
        let second_frame: Value = serde_json::from_str(second_msg.to_text().unwrap()).unwrap();
        socket
            .send(Message::Text(
                json!({
                    "type": "response.completed",
                    "response": {"id": "resp_ws_turn_2", "model": "gpt-5.4", "status": "completed", "output": []}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        (first_frame, second_frame)
    });
    let ws_provider = provider_with_base_url(&store, ws_base);
    let full_items = (0..36)
        .map(|index| json!({"role": "user", "content": format!("ws-item-{index}")}))
        .collect::<Vec<_>>();
    let session_state = ProviderSessionState::new(
        "openai",
        Map::from_iter([
            ("account_id".to_owned(), json!("acct_provider_contract")),
            ("conversation_id".to_owned(), json!("conv_ws_evidence")),
            ("continuation_scope".to_owned(), json!("persisted")),
        ]),
    )
    .unwrap();
    for (req_id, turn_items, trace) in [
        (
            "req_ws_turn_1",
            Value::Array(full_items[..16].to_vec()),
            gateway_core::diagnostics::TraceContext::new("req_ws_turn_1"),
        ),
        (
            "req_ws_turn_2",
            Value::Array(full_items.clone()),
            gateway_core::diagnostics::TraceContext::new("req_ws_turn_2"),
        ),
    ] {
        let payload = ProtocolPayload::json_object(
            "openai",
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                ("stream".to_owned(), json!(true)),
                ("store".to_owned(), json!(false)),
                ("input".to_owned(), turn_items.clone()),
            ]),
        )
        .unwrap();
        let operation = Operation::Generate(
            GenerateRequest::from_protocol_payload(payload)
                .with_provider_session_state(session_state.clone()),
        );
        let ctx = context_for_request(
            RequestAttemptContext::new(
                ModelRequestId::new(req_id).unwrap(),
                ClientApiKeyId::new("key_openai_contract").unwrap(),
            )
            .with_trace(trace.clone()),
            CancellationToken::new(),
        );
        let mut stream = Arc::clone(&ws_provider)
            .execute(planned_request("openai", operation), ctx)
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        if req_id == "req_ws_turn_2" {
            let (_, second_frame) = ws_server.await.unwrap();
            assert_eq!(second_frame["previous_response_id"], "resp_ws_turn_1");
            assert_eq!(second_frame["input"].as_array().unwrap(), &full_items[16..]);
            let snapshot = trace.snapshot().unwrap();
            assert_eq!(
                request_evidence(&snapshot, "provider.request.input")["input"]["items"],
                36
            );
            assert_eq!(
                request_evidence(&snapshot, "provider.request.outbound")["input"]["items"],
                20
            );
            break;
        }
    }
}

#[tokio::test]
async fn missing_affinity_full_request_should_preserve_client_turn_state() {
    let trace = gateway_core::diagnostics::TraceContext::new("req_unknown_turn_state");
    let mut input = json!((0..520).map(|index| json!({"role":"user", "content":format!("{index}:{}", "private-transcript".repeat(60))})).collect::<Vec<_>>());
    // 推理项分布在长历史的中部和末尾
    for index in [65, 518] {
        input[index] = json!({"type":"reasoning","summary":[],"encrypted_content":format!("private-cipher-{index}")});
    }
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_unknown_turn_state").await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(CAPTURE_COMPLETED_SSE),
        )
        .expect(1)
        .mount(&server)
        .await;
    let generation = GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                ("input".to_owned(), input.clone()),
                ("prompt_cache_key".to_owned(), json!("private-cache-key")),
                ("instructions".to_owned(), json!("private-instructions")),
                ("tools".to_owned(), json!([{"type":"function", "name":"private_tool", "parameters":{"type":"object"}}])),
            ]),
        )
        .expect("OpenAI payload")
        .with_context(Map::from_iter([
            ("use_websocket".to_owned(), json!(false)),
            ("session_id".to_owned(), json!("expired-turn-state-session")),
            ("turn_id".to_owned(), json!("turn-after-affinity-expiry")),
            ("turn_state".to_owned(), json!("unowned-turn-state")),
        ])),
    );
    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", Operation::Generate(generation)),
            AttemptContext::new(
                RequestAttemptContext::new(
                    ModelRequestId::new("req_unknown_turn_state").unwrap(),
                    ClientApiKeyId::new("key_openai_contract").unwrap(),
                )
                .with_trace(trace.clone())
                .with_request_location(Some(global_request_location())),
                NonZeroU32::new(1).unwrap(),
                SystemTime::now() + Duration::from_secs(30),
                account_policy(),
                AccountAttemptContext::new(BTreeSet::<ProviderAccountId>::new(), None, None)
                    .with_account_scope(contract_account_scope()),
                None,
                CancellationToken::new(),
            ),
        )
        .await
        .expect("prepare full replay stream");
    while let Some(event) = stream.next().await {
        event.expect("full replay response");
    }
    let requests = server
        .received_requests()
        .await
        .expect("captured full replay request");

    assert_eq!(
        captured_header_values(&requests[0], "x-codex-turn-state"),
        vec![b"unowned-turn-state".to_vec()]
    );
    let sent = captured_request_body(&requests[0]);
    assert_eq!(sent["input"], input);
    let snapshot = trace.snapshot().unwrap();
    for stage in ["provider.request.input", "provider.request.outbound"] {
        let data = request_evidence(&snapshot, stage);
        assert_eq!(data["tools"], 1);
        assert_eq!(
            data["input"],
            json!({
                "items":520, "messages":518, "reasoningItems":2, "firstReasoningIndex":65
            })
        );
    }
    assert!(sent["prompt_cache_key"].is_string());
    assert_eq!(
        request_evidence(&snapshot, "provider.request.outbound")["fields"],
        json!({"prompt_cache_key":gateway_core::diagnostics::body_fingerprint(
            &serde_json::to_vec(&sent["prompt_cache_key"]).unwrap()
        )})
    );
    let scope = request_evidence(&snapshot, "provider.request.account_scope");
    assert_eq!(scope["scope"], "unknown");
    assert!(scope["before"]["turnState"].is_object());
    assert_eq!(scope["before"]["turnState"], scope["after"]["turnState"]);
    for private in [
        "private-cache-key",
        "private-transcript",
        "private-cipher",
        "private-instructions",
        "private_tool",
        "unowned-turn-state",
    ] {
        assert!(!snapshot.to_string().contains(private));
    }
    // 即便缓存键与所有计数相同，也不能据此断定历史内容一致
    let attempt = gateway_admin::model::observability::ReplayAttempt::new(
        ProviderKind::new("openai").unwrap(),
        1,
        snapshot,
    );
    let bundle = crate::admin::initialized_test_bundle(store, server.uri()).await;
    let comparison = bundle.admin.compare_replay(&attempt, &attempt);
    assert_eq!(comparison.cache_key_equal, Some(true));
    assert_eq!(comparison.history, None);
}

#[tokio::test]
async fn same_account_continuation_forwards_only_the_current_request_turn_state() {
    // 旧版会话中可能仍有保存的轮次和 token
    for (turn, supplied) in [
        (Some("turn-same"), None),
        (Some("turn-same"), Some("client-turn-state")),
        (Some("turn-new"), Some("client-turn-state")),
        (None, Some("client-turn-state")),
    ] {
        let request = capture_turn_state_request(turn, supplied).await;
        let headers = captured_header_values(&request, "x-codex-turn-state");
        assert_eq!(
            headers,
            supplied
                .map(|value| value.as_bytes())
                .into_iter()
                .collect::<Vec<_>>()
        );
        let body = captured_request_body(&request);
        for key in ["turnState", "turn_state", "x-codex-turn-state"] {
            assert_eq!(body.get(key).and_then(Value::as_str), supplied);
            assert_eq!(
                body["client_metadata"].get(key).and_then(Value::as_str),
                supplied
            );
        }
        assert_eq!(body["input"][0]["content"][0]["text"], "current input");
        assert_eq!(body["client_metadata"]["custom"], "preserved");
    }
}

#[tokio::test]
async fn completed_response_session_state_should_not_copy_the_conversation_transcript() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_bounded_session_state").await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(CAPTURE_COMPLETED_SSE),
        )
        .expect(1)
        .mount(&server)
        .await;
    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_bounded_session_state", CancellationToken::new()),
        )
        .await
        .expect("prepare provider stream");
    let mut session_payload = None;
    while let Some(event) = stream.next().await {
        let event = event.expect("provider response");
        if let Some(update) = event.session_update() {
            session_payload = Some(update.payload().clone());
        }
    }

    assert!(
        !session_payload
            .expect("completed response session update")
            .contains_key("transcript")
    );
}

#[tokio::test]
async fn account_change_drops_only_account_bound_opaque_headers() {
    let protocol_context = Map::from_iter([(
        "opaque_request_headers".to_owned(),
        json!([
            ["x-codex-turn-state", STANDARD.encode(b"turn-first")],
            ["x-codex-turn-state", STANDARD.encode(b"turn-\x80")],
            [
                "x-codex-turn-metadata",
                STANDARD.encode(br#"{"installation_id":"client-installation","safe":true}"#)
            ],
            [
                "X-Codex-Turn-Metadata",
                STANDARD.encode(br#"{"installationId":"second-client-installation","safe":false}"#)
            ],
            ["x-openai-future", STANDARD.encode(b"keep-on-switch")]
        ]),
    )]);
    let body = json!({"model": "gpt-5.4", "input": "hello"})
        .as_object()
        .expect("request object")
        .clone();
    let same_account = capture_scoped_http_request(
        "req_header_same",
        "acct_header_same",
        "acct_header_same",
        body.clone(),
        protocol_context.clone(),
    )
    .await;
    let cross_account = capture_scoped_http_request(
        "req_header_switch",
        "acct_header_new",
        "acct_header_old",
        body,
        protocol_context,
    )
    .await;

    assert_eq!(
        captured_header_values(&same_account, "x-codex-turn-state"),
        vec![b"turn-first".to_vec(), b"turn-\x80".to_vec()]
    );
    let body = captured_request_body(&same_account);
    let installation_id = body["client_metadata"]["x-codex-installation-id"]
        .as_str()
        .expect("account installation ID");
    let metadata = captured_header_values(&same_account, "x-codex-turn-metadata");
    assert_eq!(metadata.len(), 2);
    for (raw, expected) in metadata.iter().zip([
        json!({"installation_id": installation_id, "safe": true}),
        json!({"installationId": installation_id, "safe": false}),
    ]) {
        assert_eq!(
            serde_json::from_slice::<Value>(raw).expect("turn metadata JSON"),
            expected,
        );
    }
    assert_eq!(
        captured_header_values(&same_account, "x-openai-future"),
        vec![b"keep-on-switch".to_vec()]
    );
    assert!(captured_header_values(&cross_account, "x-codex-turn-state").is_empty());
    assert!(captured_header_values(&cross_account, "x-codex-turn-metadata").is_empty());
    assert_eq!(
        captured_header_values(&cross_account, "x-openai-future"),
        vec![b"keep-on-switch".to_vec()]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn account_selection_log_should_include_affinity_observation_fields() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_affinity").await;
    let provider = provider_with_affinity(&store, Arc::new(MemorySessionAffinity::default()));
    let captured = CapturedLogs::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .without_time()
        .with_ansi(false)
        .with_target(false)
        .with_writer(captured.clone())
        .finish();
    // 该 integration test binary 没有其他 subscriber；全局安装可避免并行测试切换
    // thread-local dispatcher 时重建 tracing callsite interest 所产生的竞争
    tracing::subscriber::set_global_default(subscriber)
        .expect("install affinity observation log subscriber");

    for (request_id, prompt_cache_key, session_id) in [
        (
            "req_affinity_observation_session_first",
            "turn-cache-first",
            Some("stable-observation-session"),
        ),
        (
            "req_affinity_observation_session_second",
            "turn-cache-second",
            Some("stable-observation-session"),
        ),
        (
            "req_affinity_observation_conversation",
            "turn-cache-with-conversation",
            None,
        ),
    ] {
        let mut payload = ProtocolPayload::json_object(
            "openai",
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                ("input".to_owned(), json!("hello")),
                ("prompt_cache_key".to_owned(), json!(prompt_cache_key)),
            ]),
        )
        .expect("OpenAI payload");
        if let Some(session_id) = session_id {
            payload = payload.with_context(Map::from_iter([(
                "session_id".to_owned(),
                json!(session_id),
            )]));
        } else {
            payload = payload.with_context(Map::from_iter([(
                "conversation_id".to_owned(),
                json!("root-observation-conversation"),
            )]));
        }
        let generation = GenerateRequest::from_protocol_payload(payload);
        let stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", Operation::Generate(generation)),
                context(request_id, CancellationToken::new()),
            )
            .await
            .expect("prepare affinity observation request");
        drop(stream);
    }

    let events = captured.json_events();
    let first = selected_account_log_fields(&events, "req_affinity_observation_session_first");
    let second = selected_account_log_fields(&events, "req_affinity_observation_session_second");
    for fields in [first, second] {
        assert_eq!(fields["affinity_anchor_source"], "root-session");
        assert_eq!(fields["affinity_anchor"], "stable-observation-session");
        assert_eq!(fields["session_id"], "stable-observation-session");
        assert_eq!(fields["session_id_present"], true);
        let key_hash = fields["affinity_key_hash"]
            .as_str()
            .expect("affinity key hash");
        assert_eq!(key_hash.len(), 12);
        assert!(key_hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
    assert_eq!(
        first["affinity_key_hash"], second["affinity_key_hash"],
        "the same session must emit the same affinity hash"
    );

    let conversation =
        selected_account_log_fields(&events, "req_affinity_observation_conversation");
    assert_eq!(
        conversation["affinity_anchor_source"],
        "client-cache-preference"
    );
    assert_eq!(
        conversation["affinity_anchor"],
        conversation["affinity_key_hash"]
    );
    assert_eq!(conversation["session_id"], "");
    assert_eq!(conversation["session_id_present"], false);
    assert_ne!(
        first["affinity_key_hash"], conversation["affinity_key_hash"],
        "different anchors must not share the same affinity hash"
    );
}

#[tokio::test]
async fn subagent_requests_should_share_the_root_session_account_affinity_key() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_subagent_a").await;
    create_account(&store, "acct_subagent_b").await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(CAPTURE_COMPLETED_SSE),
        )
        .mount(&server)
        .await;
    let provider = provider_with_affinity_and_base_url(&store, Arc::clone(&affinity), server.uri());

    for (request_id, subagent_kind) in [
        ("req_root_affinity", None),
        ("req_subagent_affinity_first", Some("review")),
        ("req_subagent_affinity_second", Some("review")),
    ] {
        let mut body = Map::from_iter([
            ("model".to_owned(), json!("gpt-5.4")),
            ("input".to_owned(), json!("new task")),
            ("prompt_cache_key".to_owned(), json!("root-session-key")),
            ("session_id".to_owned(), json!("root-session")),
        ]);
        if let Some(subagent_kind) = subagent_kind {
            body.insert(
                "client_metadata".to_owned(),
                json!({"x-openai-subagent": subagent_kind}),
            );
        }
        let generation = GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("openai", body)
                .expect("OpenAI payload")
                .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))])),
        );
        let mut stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", Operation::Generate(generation)),
                context(request_id, CancellationToken::new()),
            )
            .await
            .expect("prepare subagent provider stream");
        while let Some(event) = stream.next().await {
            event.expect("subagent response");
        }
        drop(stream);
    }

    let keys = affinity.lookup_keys();
    assert!(!keys.is_empty());
    assert_eq!(affinity.binding_count(), 1);
    assert!(
        keys.iter().all(|key| key == &keys[0]),
        "root and derived subagent requests must prefer the same account"
    );
    let requests = server
        .received_requests()
        .await
        .expect("captured root and subagent requests");
    let selected_accounts = requests
        .iter()
        .filter_map(|request| request.headers.get("chatgpt-account-id"))
        .filter_map(|value| value.to_str().ok())
        .collect::<Vec<_>>();
    assert_eq!(selected_accounts.len(), 3);
    assert!(
        selected_accounts
            .iter()
            .all(|account| account == &selected_accounts[0]),
        "root and subagents should route to the same preferred account"
    );
}

#[tokio::test]
async fn explicit_session_id_should_override_turn_specific_prompt_cache_keys_for_affinity() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_session_affinity").await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let provider = provider_with_affinity(&store, Arc::clone(&affinity));

    for (request_id, prompt_cache_key) in [
        ("req_session_affinity_first", "turn-cache-first"),
        ("req_session_affinity_second", "turn-cache-second"),
    ] {
        let generation = GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(
                "openai",
                Map::from_iter([
                    ("model".to_owned(), json!("gpt-5.4")),
                    ("input".to_owned(), json!("hello")),
                    ("prompt_cache_key".to_owned(), json!(prompt_cache_key)),
                ]),
            )
            .expect("OpenAI payload")
            .with_context(Map::from_iter([(
                "session_id".to_owned(),
                json!("stable-client-session"),
            )])),
        );

        let stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", Operation::Generate(generation)),
                context(request_id, CancellationToken::new()),
            )
            .await
            .expect("prepare provider stream");
        drop(stream);
    }

    let keys = affinity.lookup_keys();
    assert!(!keys.is_empty());
    assert!(keys.iter().all(|key| key == &keys[0]));
}

#[tokio::test]
async fn affinity_quota_switch_should_clear_old_turn_state_without_a_provider_state_owner() {
    use gateway_core::account::AccountRelation::{Different, Same, Unknown};

    let observations = Arc::new(outbound::AccountObservations::default());
    let store = Arc::new(MemoryAccountStore::default());
    let first_account_id = "acct_affinity_switch_a";
    let second_account_id = "acct_affinity_switch_b";
    create_account(&store, first_account_id).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(CAPTURE_COMPLETED_SSE),
        )
        .expect(3)
        .mount(&server)
        .await;
    let (provider, quota) = provider_and_quota_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        server.uri(),
        Arc::new(TestLeaseCoordinator::default()),
        u32::try_from(DEFAULT_STREAM_MAX_RETRIES).expect("default retry budget fits u32"),
    );
    let session_id = "stable-affinity-switch-session";
    let first_payload = ProtocolPayload::json_object(
        "openai",
        Map::from_iter([
            ("model".to_owned(), json!("gpt-5.4")),
            ("input".to_owned(), json!("first request")),
            ("session_id".to_owned(), json!(session_id)),
            ("prompt_cache_key".to_owned(), json!(session_id)),
        ]),
    )
    .expect("OpenAI payload")
    .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))]));
    let mut first = Arc::clone(&provider)
        .execute(
            planned_request(
                "openai",
                Operation::Generate(GenerateRequest::from_protocol_payload(first_payload)),
            ),
            observations.context("req_affinity_switch_first"),
        )
        .await
        .expect("prepare first affinity request");
    while let Some(event) = first.next().await {
        event.expect("first affinity response");
    }
    let affinity_keys = affinity.lookup_keys();
    assert!(!affinity_keys.is_empty());
    assert!(affinity_keys.iter().all(|key| key == &affinity_keys[0]));
    assert_eq!(affinity.binding_count(), 1);

    create_account(&store, second_account_id).await;
    let first_account = store.account(first_account_id).expect("first account");
    let observed_at = SystemTime::now();
    store
        .compare_and_swap_quota(QuotaObservation {
            merge_base: None,
            quota_pause: None,
            expected_connection: None,
            plan_type: None,
            account_id: first_account.id().clone(),
            expected_revision: first_account.revision(),
            quota: OpaqueProviderData::new(Map::new()),
            observed_at,
            state: QuotaState::exhausted(QuotaEvidence::ProviderDenied, observed_at, None),
        })
        .await
        .expect("seed exhausted affinity account");
    let accounts = [
        store
            .account(first_account_id)
            .expect("first account after quota"),
        store.account(second_account_id).expect("second account"),
    ];
    quota.prepare_scheduling(&accounts).await;

    let second_payload = ProtocolPayload::json_object(
        "openai",
        Map::from_iter([
            ("model".to_owned(), json!("gpt-5.4")),
            (
                "input".to_owned(),
                json!([
                    {"type":"reasoning","summary":[],"encrypted_content":"first-cipher"},
                    {"role":"user","content":"second request","prompt_cache_breakpoint":true},
                    {"type":"reasoning","summary":[],"encrypted_content":"second-cipher"}
                ]),
            ),
            ("session_id".to_owned(), json!(session_id)),
            ("prompt_cache_key".to_owned(), json!(session_id)),
            (
                "client_metadata".to_owned(),
                json!({"ws_request_header_oai_client_session":"old-client-session"}),
            ),
        ]),
    )
    .expect("OpenAI payload")
    .with_context(Map::from_iter([
        ("use_websocket".to_owned(), json!(false)),
        ("turn_id".to_owned(), json!("turn-affinity-switch")),
        (
            "turn_state".to_owned(),
            json!("state-created-by-exhausted-account"),
        ),
    ]));
    for request_id in ["req_affinity_switch_second", "req_affinity_switch_third"] {
        let mut stream = Arc::clone(&provider)
            .execute(
                planned_request(
                    "openai",
                    Operation::Generate(GenerateRequest::from_protocol_payload(
                        second_payload.clone(),
                    )),
                ),
                observations.context(request_id),
            )
            .await
            .expect("prepare affinity request");
        while let Some(event) = stream.next().await {
            event.expect("affinity response");
        }
    }

    observations.assert_relations(&[Unknown, Different, Same]);
    let requests = server
        .received_requests()
        .await
        .expect("captured affinity requests");
    assert_eq!(requests.len(), 3);
    let first_body = captured_request_body(&requests[0]);
    assert_scoped_id(first_body["session_id"].as_str().unwrap(), session_id);
    assert_eq!(first_body["prompt_cache_key"], first_body["session_id"]);
    let second_request = &requests[1];
    let body = captured_request_body(second_request);
    assert_eq!(
        body.get("input"),
        Some(&json!([{"role": "user", "content": "second request"}]))
    );
    assert!(
        body["client_metadata"]
            .get("ws_request_header_oai_client_session")
            .is_none()
    );
    assert_ne!(body["prompt_cache_key"], first_body["prompt_cache_key"]);
    assert_eq!(body["session_id"], body["prompt_cache_key"]);
    assert_eq!(
        second_request.headers["session-id"],
        body["session_id"].as_str().unwrap()
    );
    assert_ne!(
        second_request.headers["x-client-request-id"],
        first_body["session_id"].as_str().unwrap()
    );
    assert!(captured_header_values(second_request, "x-codex-turn-state").is_empty());
    let expected_account_id = format!("chatgpt-{second_account_id}");
    for request in &requests[1..] {
        assert_eq!(request.headers["chatgpt-account-id"], expected_account_id);
    }
    // 下一次仍由 B 处理，沿用 B 首次请求的会话标识和缓存键
    let third_body = captured_request_body(&requests[2]);
    assert_eq!(
        third_body["input"],
        json!([
            {"type":"reasoning","summary":[],"encrypted_content":"first-cipher"},
            {"role":"user","content":"second request"},
            {"type":"reasoning","summary":[],"encrypted_content":"second-cipher"}
        ])
    );
    assert_eq!(third_body["session_id"], body["session_id"]);
    assert_eq!(third_body["prompt_cache_key"], body["prompt_cache_key"]);
    assert_eq!(
        third_body["client_metadata"]["ws_request_header_oai_client_session"],
        "old-client-session"
    );
}

#[tokio::test]
async fn thread_spawn_children_share_one_binding_scoped_by_client_and_root() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_thread_spawn_affinity").await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let provider = provider_with_affinity(&store, Arc::clone(&affinity));
    let thread_spawn = r#"{"subagent_kind":"thread_spawn"}"#;
    let client_key = ClientApiKeyId::new("key_openai_contract").expect("client key");
    let mut keys = Vec::new();

    for (request_id, thread_id, turn_metadata) in [
        ("req_thread_spawn_parent", None, None),
        ("req_thread_spawn_root_thread", Some("parent-session"), None),
        (
            "req_thread_spawn_first",
            Some("child-one"),
            Some(thread_spawn),
        ),
        (
            "req_thread_spawn_second",
            Some("child-two"),
            Some(thread_spawn),
        ),
        (
            "req_thread_spawn_repeat",
            Some("child-one"),
            Some(thread_spawn),
        ),
        ("req_thread_spawn_fallback", None, Some(thread_spawn)),
    ] {
        let operation = Operation::Generate(generate_with_session_context(
            "parent-session",
            thread_id,
            turn_metadata,
        ));
        keys.push(
            provider
                .request_observation(&operation, &client_key)
                .continuation
                .affinity_hash
                .expect("affinity hash"),
        );
        let stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", operation),
                context(request_id, CancellationToken::new()),
            )
            .await
            .expect("prepare provider stream");
        assert_eq!(
            stream.metadata().provider_account_id().as_str(),
            "acct_thread_spawn_affinity"
        );
        drop(stream);
    }

    assert_eq!(keys[0], keys[1], "root thread uses the existing root key");
    assert_eq!(
        keys[0], keys[5],
        "unidentified thread retains root fallback"
    );
    assert_eq!(keys[0], keys[2]);
    assert_eq!(keys[2], keys[3]);
    assert_eq!(keys[2], keys[4], "same child reuses its own key");
    assert_eq!(affinity.binding_count(), 1);
    for (root, client_key) in [
        ("other-root", client_key),
        (
            "parent-session",
            ClientApiKeyId::new("other-client").expect("client key"),
        ),
    ] {
        let operation = Operation::Generate(generate_with_session_context(
            root,
            Some("child-one"),
            Some(thread_spawn),
        ));
        assert_ne!(
            provider
                .request_observation(&operation, &client_key)
                .continuation
                .affinity_hash
                .as_ref(),
            Some(&keys[2]),
            "child identity stays scoped to both root and client"
        );
    }
}

#[tokio::test]
async fn queued_children_follow_root_migration_without_interrupting_the_running_parent() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_subagent_a").await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let leases = Arc::new(TestLeaseCoordinator::default());
    let operation = |thread_id: &str| {
        Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(
                "openai",
                Map::from_iter([
                    ("model".to_owned(), json!("gpt-5.4")),
                    (
                        "input".to_owned(),
                        json!([{"role":"user", "content":"keep the complete transcript"}]),
                    ),
                    ("session_id".to_owned(), json!("parent-session")),
                    ("thread_id".to_owned(), json!(thread_id)),
                    ("turnState".to_owned(), json!("client-turn-state")),
                ]),
            )
            .expect("payload")
            .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))])),
        ))
    };
    let created = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_scope_capture\",\"status\":\"in_progress\"}}\n\n";
    let (parent_url, release_parent, parent_started, parent_server) =
        paused_chunked_sse_server(created.to_owned(), CAPTURE_COMPLETED_SSE.to_owned()).await;
    let parent_provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        parent_url,
        Arc::clone(&leases),
    );
    let mut parent = parent_provider
        .execute(
            planned_request("openai", operation("parent-session")),
            context("req_parent_running", CancellationToken::new()),
        )
        .await
        .expect("parent selection");
    let root_account = parent.metadata().provider_account_id().clone();
    let parent_task = tokio::spawn(async move {
        let mut completed = false;
        while let Some(event) = parent.next().await {
            let event = event.expect("parent remains successful on its original account");
            completed |= event
                .canonical_facts()
                .iter()
                .any(|event| matches!(event, GatewayEvent::Completed(_)));
        }
        assert!(completed, "parent completion must be observed");
    });
    timeout(Duration::from_secs(5), parent_started)
        .await
        .expect("parent start timeout")
        .expect("parent started");

    create_account(&store, "acct_subagent_b").await;
    store.set_scheduling(
        "acct_subagent_b",
        None,
        AccountWeight::new(100).expect("weight"),
    );
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("{created}{CAPTURE_COMPLETED_SSE}"),
            "text/event-stream",
        ))
        .expect(2)
        .mount(&server)
        .await;
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        server.uri(),
        Arc::clone(&leases),
    );
    let child = Arc::clone(&provider)
        .execute(
            planned_request("openai", operation("child-one")),
            context("req_child_inherit", CancellationToken::new()),
        )
        .await
        .expect("initial child selection");
    assert_eq!(
        child.metadata().provider_account_id(),
        &root_account,
        "root preference outranks B's weight"
    );
    drop(child);

    // 子线程只能排队；根请求换号后队列跟随新绑定，迟到的父响应不能改回 A
    leases
        .busy_accounts
        .lock()
        .expect("busy accounts")
        .insert(root_account.clone());
    let mut queued_child = Box::pin(provider.clone().execute(
        planned_request("openai", operation("child-one")),
        context("req_child_waiting_for_root", CancellationToken::new()),
    ));
    assert!(futures::FutureExt::now_or_never(queued_child.as_mut()).is_none());
    drop(
        provider
            .clone()
            .execute(
                planned_request("openai", operation("parent-session")),
                context("req_root_migration", CancellationToken::new()),
            )
            .await
            .unwrap(),
    );
    let resumed_child = queued_child.await.unwrap();
    assert_eq!(
        resumed_child.metadata().provider_account_id().as_str(),
        "acct_subagent_b"
    );
    drop(resumed_child);
    for thread in ["child-one", "cold-child"] {
        // 已知原账号的子请求清理旧 token；冷启动子请求不能仅凭根绑定历史推断归属
        let request_context = if thread == "child-one" {
            context_with_state_owner("req_child_busy", "acct_subagent_a")
        } else {
            context("req_child_busy", CancellationToken::new())
        };
        let mut child = Arc::clone(&provider)
            .execute(
                planned_request("openai", operation(thread)),
                request_context,
            )
            .await
            .expect("child busy fallback");
        assert_eq!(
            child.metadata().provider_account_id().as_str(),
            "acct_subagent_b"
        );
        let mut completed = false;
        while let Some(event) = child.next().await {
            let event = event.expect("child completes on B");
            completed |= event
                .canonical_facts()
                .iter()
                .any(|event| matches!(event, GatewayEvent::Completed(_)));
        }
        assert!(completed, "child completion must be observed");
    }
    assert!(
        !parent_task.is_finished(),
        "child failover must not interrupt the active parent"
    );
    release_parent
        .send(())
        .expect("release parent after child success");
    timeout(Duration::from_secs(5), parent_task)
        .await
        .expect("parent completion timeout")
        .expect("parent task");
    parent_server.await.expect("parent server");
    leases.busy_accounts.lock().expect("busy accounts").clear();

    for (thread, expected) in [
        ("parent-session", "acct_subagent_b"),
        ("child-one", "acct_subagent_b"),
        ("cold-child", "acct_subagent_b"),
        ("new-sibling", "acct_subagent_b"),
    ] {
        let stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", operation(thread)),
                context("req_after_parent_completion", CancellationToken::new()),
            )
            .await
            .expect("selection after parent completion");
        assert_eq!(
            stream.metadata().provider_account_id().as_str(),
            expected,
            "thread {thread}"
        );
        drop(stream);
    }
    assert_eq!(affinity.binding_count(), 1);
    let requests = server.received_requests().await.expect("child requests");
    assert_eq!(requests.len(), 2);
    for (request, expected_turn_state) in requests
        .iter()
        .zip([Vec::<Vec<u8>>::new(), vec![b"client-turn-state".to_vec()]])
    {
        assert_eq!(
            captured_header_values(request, "x-codex-turn-state"),
            expected_turn_state
        );
        assert_eq!(
            captured_request_body(request).get("input"),
            Some(&json!([{"role":"user", "content":"keep the complete transcript"}]))
        );
        assert_eq!(
            request
                .headers
                .get("chatgpt-account-id")
                .and_then(|header| header.to_str().ok()),
            Some("chatgpt-acct_subagent_b")
        );
    }
    server.verify().await;
}

#[tokio::test]
async fn failed_child_after_migration_does_not_restore_the_old_session_account() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_subagent_a").await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let leases = Arc::new(TestLeaseCoordinator::default());
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/alpha/search"))
        .respond_with(
            ResponseTemplate::new(500).set_body_json(json!({"error":{"message":"upstream busy"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        server.uri(),
        Arc::clone(&leases),
    );
    for thread in [None, Some("child")] {
        let stream = Arc::clone(&provider)
            .execute(
                planned_request(
                    "openai",
                    Operation::Generate(generate_with_session_context("root", thread, None)),
                ),
                context("req_seed_child_failure", CancellationToken::new()),
            )
            .await
            .expect("initial binding");
        assert_eq!(
            stream.metadata().provider_account_id().as_str(),
            "acct_subagent_a"
        );
        drop(stream);
    }
    create_account(&store, "acct_subagent_b").await;
    leases
        .busy_accounts
        .lock()
        .expect("busy accounts")
        .insert(ProviderAccountId::new("acct_subagent_a").expect("account ID"));
    drop(
        provider
            .clone()
            .execute(
                planned_request(
                    "openai",
                    Operation::Generate(generate_with_session_context("root", None, None)),
                ),
                context("req_root_before_child_failure", CancellationToken::new()),
            )
            .await
            .unwrap(),
    );
    let search = Operation::Search(StandaloneSearchRequest::from_raw_json(
        RawJsonPayload::new(
            "openai",
            Bytes::from_static(br#"{"id":"root","thread_id":"child","commands":{}}"#),
        )
        .expect("search payload"),
    ));
    let mut child = Arc::clone(&provider)
        .execute(
            planned_provider_endpoint_request("openai", search),
            context("req_failed_child", CancellationToken::new()),
        )
        .await
        .expect("child fallback selection");
    assert_eq!(
        child.metadata().provider_account_id().as_str(),
        "acct_subagent_b"
    );
    let error = loop {
        match child.next().await {
            Some(Err(error)) => break error,
            Some(Ok(_)) => {}
            None => panic!("expected upstream failure"),
        }
    };
    assert_eq!(error.upstream_status(), Some(500));
    drop(child);
    leases.busy_accounts.lock().expect("busy accounts").clear();
    for thread in [None, Some("child")] {
        let stream = Arc::clone(&provider)
            .execute(
                planned_request(
                    "openai",
                    Operation::Generate(generate_with_session_context("root", thread, None)),
                ),
                context("req_after_child_failure", CancellationToken::new()),
            )
            .await
            .expect("binding after failure");
        assert_eq!(
            stream.metadata().provider_account_id().as_str(),
            "acct_subagent_b",
            "new requests follow the admitted session account"
        );
        drop(stream);
    }
    assert_eq!(affinity.binding_count(), 1);
    server.verify().await;
}

#[tokio::test]
async fn local_conversation_state_without_explicit_session_does_not_create_binding() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_local_affinity").await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let generation = GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                ("input".to_owned(), json!("hello")),
            ]),
        )
        .expect("OpenAI payload"),
    )
    .with_provider_session_state(
        ProviderSessionState::new(
            "openai",
            Map::from_iter([
                ("account_id".to_owned(), json!("acct_local_affinity")),
                (
                    "conversation_id".to_owned(),
                    json!("lc_UppercaseBase64ConversationId"),
                ),
                ("continuation_scope".to_owned(), json!("replay_required")),
                ("transcript".to_owned(), json!([])),
            ]),
        )
        .expect("provider session state"),
    );

    let stream = provider_with_affinity(&store, Arc::clone(&affinity))
        .execute(
            planned_request("openai", Operation::Generate(generation)),
            context("req_local_affinity", CancellationToken::new()),
        )
        .await
        .expect("prepare provider stream");
    drop(stream);

    assert!(affinity.lookup_keys().is_empty());
    assert_eq!(affinity.binding_count(), 0);
}

#[tokio::test]
async fn completed_response_persists_session_affinity_before_stream_consumer_stops_polling() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_completed_affinity").await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(concat!(
                    "event: response.created\n",
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_affinity\",\"model\":\"gpt-5.4\",\"service_tier\":\"default\"}}\n\n",
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_affinity\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n"
                )),
        )
        .mount(&server)
        .await;
    let generation = GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                ("input".to_owned(), json!("hello")),
                ("session_id".to_owned(), json!("affinity-key")),
                ("service_tier".to_owned(), json!("priority")),
            ]),
        )
        .expect("OpenAI payload")
        .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))])),
    );
    let mut stream =
        provider_with_affinity_and_base_url(&store, Arc::clone(&affinity), server.uri())
            .execute(
                planned_request("openai", Operation::Generate(generation)),
                context("req_completed_affinity", CancellationToken::new()),
            )
            .await
            .expect("prepare provider stream");

    let mut observed_service_tier = None;
    let mut upstream_service_tier = None;
    while let Some(event) = stream.next().await {
        let event = event.expect("provider event");
        if let Some(observation) = event.response_observation() {
            if let Some(service_tier) = observation.service_tier() {
                observed_service_tier = Some(service_tier.to_owned());
            }
            upstream_service_tier = observation
                .provider_metadata()
                .and_then(|metadata| serde_json::from_str::<Value>(metadata.as_json()).ok())
                .and_then(|metadata| {
                    metadata
                        .get("upstreamServiceTier")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .or(upstream_service_tier);
        }
        if event
            .canonical_facts()
            .iter()
            .any(|event| matches!(event, GatewayEvent::Completed(_)))
        {
            break;
        }
    }
    drop(stream);

    assert_eq!(affinity.binding_count(), 1);
    assert_eq!(observed_service_tier.as_deref(), Some("priority"));
    assert_eq!(upstream_service_tier.as_deref(), Some("default"));
}

async fn seed_service_tiers(store: &MemoryAccountStore, id: &str, model: &str, tiers: &[&str]) {
    let tiers: Vec<_> = tiers
        .iter()
        .map(|id| json!({"id":id,"name":id,"description":""}))
        .collect();
    seed_account_catalog(
        store,
        id,
        0,
        json!({"models":[{
            "slug":model, "display_name":model, "service_tiers":tiers,
        }]}),
    )
    .await;
}

async fn seed_account_catalog(store: &MemoryAccountStore, id: &str, protocol: u8, catalog: Value) {
    use gateway_core::account::AccountCatalogObservation;
    let account = store.account(id).unwrap();
    let mut document = vec![protocol];
    serde_json::to_writer(&mut document, &catalog).unwrap();
    assert!(
        store
            .save_account_catalog(
                &AccountCatalogObservation {
                    account_id: account.id().clone(),
                    revision: account.revision(),
                    plan: account.plan_type().map(str::to_owned),
                    etag: None,
                    observed_at: SystemTime::now(),
                },
                &document
            )
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn responses_should_observe_and_bill_the_outbound_service_tier_on_both_transports() {
    for use_websocket in [false, true] {
        let regular_cases = [
            (
                FastMode::Default,
                None,
                Some(json!("priority")),
                Some("default"),
                Some("priority"),
                Some(6_875_000),
            ),
            (
                FastMode::Default,
                None,
                Some(json!("priority")),
                None,
                Some("priority"),
                Some(6_875_000),
            ),
            (
                FastMode::Default,
                None,
                Some(json!("default")),
                Some("priority"),
                Some("default"),
                Some(3_437_500),
            ),
            (
                FastMode::Default,
                None,
                None,
                Some("priority"),
                None,
                Some(3_437_500),
            ),
            (
                FastMode::Disabled,
                None,
                Some(json!("priority")),
                Some("priority"),
                Some("default"),
                Some(3_437_500),
            ),
            (
                FastMode::Disabled,
                None,
                Some(json!("fast")),
                None,
                Some("default"),
                Some(3_437_500),
            ),
            (
                FastMode::Disabled,
                None,
                Some(json!("default")),
                None,
                Some("default"),
                Some(3_437_500),
            ),
            (FastMode::Disabled, None, None, None, None, Some(3_437_500)),
            (
                FastMode::Disabled,
                None,
                Some(json!("flex")),
                None,
                Some("flex"),
                Some(1_720_000),
            ),
            (
                FastMode::Disabled,
                None,
                Some(json!("ultrafast")),
                None,
                Some("default"),
                Some(3_437_500),
            ),
            (
                FastMode::Enabled,
                Some("priority"),
                None,
                Some("default"),
                Some("priority"),
                Some(6_875_000),
            ),
            (
                FastMode::Enabled,
                Some("priority"),
                Some(Value::Null),
                Some("default"),
                Some("priority"),
                Some(6_875_000),
            ),
            (
                FastMode::Enabled,
                Some("priority"),
                Some(json!("default")),
                Some("default"),
                Some("priority"),
                Some(6_875_000),
            ),
            (
                FastMode::Enabled,
                Some("priority"),
                Some(json!("priority")),
                None,
                Some("priority"),
                Some(6_875_000),
            ),
            (
                FastMode::Enabled,
                Some("priority"),
                Some(json!("flex")),
                None,
                Some("priority"),
                Some(6_875_000),
            ),
            (
                FastMode::Enabled,
                Some("priority"),
                Some(json!("ultrafast")),
                None,
                Some("priority"),
                Some(6_875_000),
            ),
            (
                FastMode::Enabled,
                Some("priority"),
                Some(json!("auto")),
                None,
                Some("priority"),
                Some(6_875_000),
            ),
            (FastMode::Enabled, None, None, None, None, Some(3_437_500)),
            (
                FastMode::Enabled,
                Some("ultrafast"),
                Some(json!("ultrafast")),
                None,
                Some("default"),
                Some(3_437_500),
            ),
            (
                FastMode::Enabled,
                None,
                Some(json!("default")),
                None,
                Some("default"),
                Some(3_437_500),
            ),
            (
                FastMode::Default,
                None,
                Some(json!("ultrafast")),
                None,
                Some("ultrafast"),
                None,
            ),
            (
                FastMode::Ultrafast,
                Some("ultrafast"),
                None,
                Some("default"),
                Some("ultrafast"),
                None,
            ),
            (
                FastMode::Ultrafast,
                Some("ultrafast"),
                Some(json!("priority")),
                None,
                Some("ultrafast"),
                None,
            ),
            (
                FastMode::Ultrafast,
                Some("ultrafast"),
                Some(json!("flex")),
                None,
                Some("ultrafast"),
                None,
            ),
            (
                FastMode::Ultrafast,
                Some("priority"),
                None,
                Some("default"),
                Some("priority"),
                Some(6_875_000),
            ),
            (
                FastMode::Ultrafast,
                Some("priority"),
                Some(json!("default")),
                None,
                Some("priority"),
                Some(6_875_000),
            ),
            (
                FastMode::Ultrafast,
                Some("priority"),
                Some(Value::Null),
                None,
                Some("priority"),
                Some(6_875_000),
            ),
            (
                FastMode::Ultrafast,
                Some("priority"),
                Some(json!("priority")),
                None,
                Some("priority"),
                Some(6_875_000),
            ),
            (FastMode::Ultrafast, None, None, None, None, Some(3_437_500)),
            (
                FastMode::Ultrafast,
                None,
                Some(json!("priority")),
                None,
                Some("default"),
                Some(3_437_500),
            ),
        ];
        let guardian_cases = [
            ("reviewer", None, 3_437_500),
            ("Reviewer", Some("priority"), 6_875_000),
            ("classifier", None, 3_437_500),
            ("guardian_classifier", None, 3_437_500),
            ("guardian_housekeeper", Some("default"), 3_437_500),
            ("guardian_housekeeper", None, 3_437_500),
        ]
        .map(|(role, expected_tier, cost)| {
            (
                Some(role),
                (
                    FastMode::Enabled,
                    Some("priority"),
                    if role == "guardian_housekeeper" {
                        expected_tier.map(|tier| json!(tier))
                    } else {
                        Some(json!("flex"))
                    },
                    None,
                    expected_tier,
                    Some(cost),
                ),
            )
        });
        for (
            guardian,
            (fast_mode, advertised_tier, requested, reported, expected_tier, expected_cost),
        ) in regular_cases
            .into_iter()
            .map(|case| (None, case))
            .chain(guardian_cases)
        {
            let store = Arc::new(MemoryAccountStore::default());
            create_account(&store, "acct_provider_contract").await;
            // 同名模型的聚合画像来自另一个分组，故意与本次能选的账号声明相反
            let other = "acct_other_tier_catalog";
            create_account(&store, other).await;
            seed_service_tiers(
                &store,
                "acct_provider_contract",
                "gpt-5.4",
                advertised_tier.as_slice(),
            )
            .await;
            seed_service_tiers(
                &store,
                other,
                "gpt-5.4",
                if advertised_tier.is_some() {
                    &[]
                } else {
                    &["priority", "ultrafast"]
                },
            )
            .await;
            let mut created =
                json!({"type":"response.created","response":{"id":"resp_tier","model":"gpt-5.4"}});
            let mut completed = json!({
                "type":"response.completed",
                "response":{
                    "id":"resp_tier","model":"gpt-5.4","status":"completed","output":[],
                    "usage":{"input_tokens":100,"output_tokens":10,"input_tokens_details":{"cached_tokens":25,"cache_write_tokens":0},"total_tokens":110}
                }
            });
            if let Some(reported) = reported {
                created["response"]["service_tier"] = json!("auto");
                completed["response"]["service_tier"] = json!(reported);
            }
            let response_frames = format!(
                "event: response.created\ndata: {created}\n\nevent: response.completed\ndata: {completed}\n\n"
            );
            let expected_messages = vec![created.to_string(), completed.to_string()];
            let (base_url, http_server, websocket_server) = if use_websocket {
                let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
                let base_url = format!("http://{}", listener.local_addr().expect("address"));
                let server = tokio::spawn(async move {
                    let (socket, _) = listener.accept().await.expect("accept WebSocket");
                    let mut headers = None;
                    let mut websocket = crate::transport::accept_codex_test_websocket_with(
                        socket,
                        |request, response| {
                            headers = Some(request.headers().clone());
                            response.headers_mut().insert(
                                "sec-websocket-extensions",
                                "permessage-deflate".parse().unwrap(),
                            );
                        },
                    )
                    .await;
                    let request = websocket.next().await.expect("request").expect("frame");
                    let request: Value = serde_json::from_str(request.to_text().expect("text"))
                        .expect("request JSON");
                    for event in [created, completed] {
                        websocket
                            .send(Message::Text(event.to_string().into()))
                            .await
                            .expect("response");
                    }
                    (headers.unwrap(), request)
                });
                (base_url, None, Some(server))
            } else {
                let server = MockServer::start().await;
                Mock::given(method("POST"))
                    .and(path("/codex/responses"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_raw(response_frames.clone(), "text/event-stream"),
                    )
                    .expect(1)
                    .mount(&server)
                    .await;
                (server.uri(), Some(server), None)
            };
            let mut body = Map::from_iter([
                ("model".to_owned(), json!("gpt-5.4")),
                ("input".to_owned(), json!("hello")),
                // OAuth 会移除顶层 metadata，用 client_metadata 校验嵌套档位不被改写
                (
                    "client_metadata".to_owned(),
                    json!({"service_tier":"priority","text":"fast priority"}),
                ),
            ]);
            if let Some(requested) = &requested {
                body.insert("service_tier".to_owned(), json!(requested));
            }
            let mut protocol_context =
                Map::from_iter([("use_websocket".to_owned(), json!(use_websocket))]);
            if let Some(role) = guardian {
                let mut headers = vec![json!([
                    "x-codex-routing-hint",
                    STANDARD.encode("client-hint")
                ])];
                if matches!(role, "guardian_classifier" | "guardian_housekeeper") {
                    let turn = if role == "guardian_classifier" {
                        json!({"thread_source":role, "turn_trigger":role})
                    } else {
                        json!({"turn_trigger":role})
                    };
                    body.get_mut("client_metadata").unwrap()["x-openai-subagent"] =
                        json!("guardian");
                    body.get_mut("client_metadata").unwrap()["x-codex-turn-metadata"] =
                        json!(turn.to_string());
                } else {
                    headers.push(json!(["x-codex-guardian", STANDARD.encode(role)]));
                }
                protocol_context.insert("opaque_request_headers".to_owned(), json!(headers));
            }
            let payload = ProtocolPayload::json_object("openai", body.clone())
                .expect("payload")
                .with_context(protocol_context);
            let operation = Operation::Generate(GenerateRequest::from_protocol_payload(payload));
            let original = operation.clone();
            let provider = provider_with_catalog_and_base_url(&store, base_url).await;
            let catalog = provider.query_model_capabilities().await.unwrap();
            let groups: Vec<_> = (1..=2)
                .map(|id| {
                    gateway_core::routing::AccountGroupId::new(format!("grp_{id:032x}")).unwrap()
                })
                .collect();
            let provider_kind = ProviderKind::new("openai").unwrap();
            // 同一个 Key 绑定两个互不相交的账号组，另一个组不能改写本次账号的档位
            let scope = Arc::new(FrozenAccountScope::new(
                Arc::new(
                    RuntimeAccountDirectory::new(
                        ["acct_provider_contract", other]
                            .into_iter()
                            .zip(&groups)
                            .map(|(id, group)| {
                                (
                                    ProviderAccountId::new(id).unwrap(),
                                    RuntimeAccount::new(
                                        provider_kind.clone(),
                                        [group.clone()].into(),
                                    ),
                                )
                            })
                            .collect(),
                    )
                    .with_group_fast_modes(
                        [
                            (groups[0].clone(), fast_mode),
                            (
                                groups[1].clone(),
                                if fast_mode == FastMode::Disabled {
                                    FastMode::Enabled
                                } else {
                                    FastMode::Disabled
                                },
                            ),
                        ]
                        .into(),
                    ),
                ),
                ClientRoutingScope::restricted(
                    groups
                        .iter()
                        .map(|id| {
                            gateway_core::routing::RoutingGroupSnapshot::new(
                                id.clone(),
                                id.to_string(),
                            )
                        })
                        .collect(),
                    groups.into_iter().collect(),
                    [provider_kind].into(),
                )
                .unwrap(),
            ));
            let context = AttemptContext::new(
                RequestAttemptContext::new(
                    ModelRequestId::new("req_service_tier").unwrap(),
                    ClientApiKeyId::new("key_openai_contract").unwrap(),
                ),
                NonZeroU32::MIN,
                SystemTime::now() + Duration::from_secs(30),
                account_policy(),
                AccountAttemptContext::new(
                    BTreeSet::new(),
                    Some(ProviderAccountId::new("acct_provider_contract").unwrap()),
                    None,
                )
                .with_account_scope(scope),
                None,
                CancellationToken::new(),
            );
            let mut stream = provider
                .execute(
                    planned_request_with_presentation(
                        "openai",
                        operation.clone(),
                        "gpt-5.4",
                        catalog[0].presentation().cloned(),
                    ),
                    context,
                )
                .await
                .expect("provider stream");
            let mut observations = Vec::new();
            let mut costs = Vec::new();
            let mut raw_response = Vec::new();
            let mut raw_messages = Vec::new();
            while let Some(event) = stream.next().await {
                let event = event.expect("provider event");
                if let Some(observation) = event.response_observation() {
                    observations.push(observation.clone());
                }
                for fact in event.canonical_facts() {
                    if let GatewayEvent::CalculatedCost(cost) = fact {
                        costs.push(cost.total().amount().scaled());
                    }
                }
                if let Some(frame) = event.wire_event().and_then(|wire| wire.raw_sse_frame()) {
                    raw_response.extend_from_slice(frame);
                }
                if let Some(message) = event
                    .wire_event()
                    .and_then(|wire| wire.raw_websocket_message())
                {
                    raw_messages.push(message.to_owned());
                }
            }
            let (headers, outbound) = if let Some(server) = http_server {
                server.verify().await;
                let requests = server.received_requests().await.expect("upstream requests");
                (
                    requests[0].headers.clone(),
                    captured_request_body(&requests[0]),
                )
            } else {
                websocket_server
                    .expect("WebSocket server")
                    .await
                    .expect("server task")
            };
            let expected_hint = matches!(guardian, None | Some("Reviewer")).then(|| {
                expected_tier.map_or_else(
                    || "model=gpt-5.4".to_owned(),
                    |tier| format!("model=gpt-5.4;tier={tier}"),
                )
            });
            assert_eq!(
                headers
                    .get("x-codex-guardian")
                    .map(|value| value.to_str().unwrap()),
                match guardian {
                    Some("guardian_classifier") => Some("classifier"),
                    Some("guardian_housekeeper") => None,
                    other => other,
                }
            );
            if !use_websocket
                && matches!(
                    guardian,
                    Some("classifier" | "guardian_classifier" | "guardian_housekeeper")
                )
            {
                assert!(headers.get("content-encoding").is_none());
            }
            assert_eq!(
                headers
                    .get("x-codex-routing-hint")
                    .map(|value| value.to_str().unwrap()),
                expected_hint.as_deref()
            );
            // 显式 null 与缺失都不产生观测档位，但透传时正文应保留 null
            let expected_field = expected_tier.map(|tier| json!(tier));
            assert_eq!(
                outbound.get("service_tier"),
                expected_field
                    .as_ref()
                    .or(requested.as_ref().filter(|tier| tier.is_null()))
            );
            assert_eq!(operation, original);
            for (field, value) in body["client_metadata"]
                .as_object()
                .expect("client metadata")
            {
                if field == "x-codex-turn-metadata" {
                    let sent: Value =
                        serde_json::from_str(outbound["client_metadata"][field].as_str().unwrap())
                            .unwrap();
                    let source: Map<String, Value> =
                        serde_json::from_str(value.as_str().unwrap()).unwrap();
                    for (key, value) in source {
                        assert_eq!(sent[&key], value);
                    }
                } else {
                    assert_eq!(&outbound["client_metadata"][field], value);
                }
            }
            assert!(!observations.is_empty());
            for observation in &observations {
                assert_eq!(
                    observation.service_tier(),
                    expected_tier,
                    "WebSocket={use_websocket}"
                );
            }
            let metadata: Value = serde_json::from_str(
                observations
                    .last()
                    .expect("final observation")
                    .provider_metadata()
                    .expect("metadata")
                    .as_json(),
            )
            .expect("metadata JSON");
            assert_eq!(
                metadata.get("requestedServiceTier").and_then(Value::as_str),
                expected_tier
            );
            assert_eq!(
                metadata.get("upstreamServiceTier").and_then(Value::as_str),
                reported
            );
            assert_eq!(
                costs,
                expected_cost.into_iter().collect::<Vec<_>>(),
                "WebSocket={use_websocket}, requested={requested:?}, reported={reported:?}"
            );
            if use_websocket {
                assert_eq!(raw_messages, expected_messages);
            } else {
                assert_eq!(raw_response, response_frames.as_bytes());
            }
        }
    }
}

#[tokio::test]
async fn response_failed_before_semantic_output_is_atomic_and_persists_quota_lock() {
    let store = Arc::new(MemoryAccountStore::default());
    let account_id = "acct_atomic_failure";
    create_account(&store, account_id).await;
    let (base_url, release, _first_chunk_sent, server) = paused_chunked_sse_server(
        concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_atomic_failure\",\"model\":\"gpt-5.4\",\"status\":\"in_progress\"}}\n\n",
            "event: response.failed\n",
            "data: {\"type\":\"response.failed\",\"status_code\":429,\"retry_after_seconds\":17,\"response\":{\"id\":\"resp_atomic_failure\",\"status\":\"failed\",\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"atomic upstream failure\"}}}\n\n"
        )
        .to_owned(),
        String::new(),
    )
    .await;
    let mut stream = provider_with_base_url(&store, base_url)
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_atomic_failure", CancellationToken::new()),
        )
        .await
        .expect("prepare provider stream");
    let mut visible_before_error = 0;
    let mut failure = loop {
        match stream.next().await {
            Some(Ok(event)) => visible_before_error += usize::from(event.has_client_event()),
            Some(Err(error)) => break error,
            None => panic!("response.failed must produce a typed failure"),
        }
    };

    assert_eq!(visible_before_error, 0);
    assert_eq!(failure.kind(), ProviderErrorKind::RateLimited);
    assert_eq!(failure.send_state(), UpstreamSendState::Sent);
    assert_eq!(failure.upstream_status(), Some(429));
    assert!(failure.replay_is_safe());
    assert_eq!(
        failure
            .raw_upstream_error()
            .expect("raw response.failed data")
            .as_str(),
        r#"{"type":"response.failed","status_code":429,"retry_after_seconds":17,"response":{"id":"resp_atomic_failure","status":"failed","error":{"code":"rate_limit_exceeded","message":"atomic upstream failure"}}}"#
    );
    let events = failure.take_atomic_client_events();
    assert_eq!(
        events
            .iter()
            .filter_map(|event| event.wire_event()?.event_type())
            .collect::<Vec<_>>(),
        vec!["response.created", "response.failed"]
    );
    let account = store.account(account_id).expect("rate-limited account");
    assert_eq!(account.credential_state(), CredentialState::Ready);
    assert_eq!(account.quota().access(), QuotaAccessState::Unknown);
    let _ = release.send(());
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn official_usage_limit_failure_persists_fact_without_fabricating_usage() {
    let store = Arc::new(MemoryAccountStore::default());
    let account_id = "acct_usage_limit_request_path";
    let reset_at = 1_900_000_000;
    create_account(&store, account_id).await;
    store.enable_quota_credits(account_id);
    let account = store.account(account_id).expect("created account");
    let observed_at = SystemTime::now();
    store
        .compare_and_swap_quota(QuotaObservation {
            merge_base: None,
            quota_pause: None,
            expected_connection: None,
            plan_type: None,
            account_id: account.id().clone(),
            expected_revision: account.revision(),
            quota: OpaqueProviderData::new(
                json!({
                    "rate_limit": {
                        "allowed": true,
                        "limit_reached": false,
                        "primary_window": {"used_percent": 99, "reset_at": reset_at},
                        "secondary_window": {"used_percent": 0}
                    }
                })
                .as_object()
                .expect("stale quota object")
                .clone(),
            ),
            observed_at,
            state: QuotaState::allowed(observed_at),
        })
        .await
        .expect("seed stale passive quota");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .and(header("authorization", format!("Bearer at-{account_id}")))
        // 失败后的补查只更新观察时间，即使响应满足恢复条件，
        // 也不能覆盖本次推理刚确认的耗尽；恢复由独立的主动刷新判断
        .respond_with(
            ResponseTemplate::new(200)
                // 验证后台 usage 同步不能把原始的额度错误响应拖到查询完成之后
                .set_delay(Duration::from_millis(750))
                .set_body_json(json!({
                    "rate_limit": {
                        "allowed": true,
                        "limit_reached": false,
                        "primary_window": {"used_percent": 0, "reset_at": reset_at + 18_000},
                        "secondary_window": {"used_percent": 0}
                    }
                })),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "error": {
                "type": "usage_limit_reached",
                "message": "usage limit reached",
                "resets_at": reset_at
            }
        })))
        .mount(&server)
        .await;

    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_usage_limit_confirm", CancellationToken::new()),
        )
        .await
        .expect("prepare provider stream");
    let failure = timeout(Duration::from_millis(300), async {
        loop {
            match stream.next().await {
                Some(Ok(_)) => {}
                Some(Err(error)) => break error,
                None => panic!("usage-limit failure must surface a typed failure"),
            }
        }
    })
    .await
    .expect("usage refresh must not block the original quota failure");

    assert_eq!(failure.kind(), ProviderErrorKind::QuotaExhausted);
    let account = store.account(account_id).expect("usage-limit account");
    assert_eq!(account.quota().access(), QuotaAccessState::Exhausted);
    assert_eq!(
        account.quota().evidence(),
        Some(QuotaEvidence::UsageLimitReached)
    );
    assert_eq!(
        account.quota().reset_at(),
        Some(
            chrono::DateTime::from_timestamp(reset_at, 0)
                .unwrap()
                .into()
        )
    );
    let projected = store
        .get_quotas(&[account.id().clone()])
        .await
        .expect("read immediate quota projection")
        .into_iter()
        .next()
        .expect("confirmed quota observation");
    let projected_observed_at = projected.observed_at;
    let projected = Value::Object(projected.quota.into_inner());
    assert_eq!(
        projected
            .pointer("/rate_limit/primary_window/used_percent")
            .and_then(Value::as_u64),
        Some(99)
    );
    assert_eq!(
        projected
            .pointer("/rate_limit/secondary_window/used_percent")
            .and_then(Value::as_u64),
        Some(0),
        "request failure must not rewrite the raw display document"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let requests = server.received_requests().await.expect("received requests");
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.url.path() == "/api/codex/usage")
            .count(),
        0,
        "usage refresh must wait for the upstream quota settlement delay"
    );

    timeout(Duration::from_secs(5), async {
        loop {
            let observations = store
                .get_quotas(&[account.id().clone()])
                .await
                .expect("quota observations");
            if observations
                .first()
                .is_some_and(|observation| observation.observed_at > projected_observed_at)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("background usage refresh must complete");
    let observation = store
        .get_quotas(&[account.id().clone()])
        .await
        .expect("read refreshed quota")
        .into_iter()
        .next()
        .expect("authoritative quota projection");
    assert!(observation.observed_at > projected_observed_at);
    let quota = Value::Object(observation.quota.into_inner());
    assert_eq!(
        quota
            .pointer("/rate_limit/primary_window/used_percent")
            .and_then(Value::as_u64),
        Some(99)
    );
    assert_eq!(
        quota
            .pointer("/rate_limit/primary_window/reset_at")
            .and_then(Value::as_i64),
        Some(reset_at)
    );
    assert_eq!(
        quota
            .pointer("/rate_limit/secondary_window/used_percent")
            .and_then(Value::as_u64),
        Some(0),
        "a blocked refresh must preserve the raw quota document"
    );
    let requests = server.received_requests().await.expect("received requests");
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.url.path() == "/api/codex/usage")
            .count(),
        1
    );
    assert_eq!(
        store
            .account(account_id)
            .expect("account after stale full usage refresh")
            .quota()
            .access(),
        QuotaAccessState::Exhausted,
        "a failure follow-up must preserve access even when the reset recovery condition is met"
    );
}

#[tokio::test]
async fn usage_limit_failure_recovers_with_credits_without_replaying_the_failed_request() {
    for enabled in [false, true] {
        let store = Arc::new(MemoryAccountStore::default());
        let account_id = "acct_provider_contract";
        create_account(&store, account_id).await;
        if enabled {
            store.enable_quota_credits(account_id);
        }
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/codex/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "rate_limit": {
                    "allowed": false,
                    "limit_reached": true,
                    "primary_window": {"used_percent": 100, "reset_at": 1_900_000_000}
                },
                "credits": {"has_credits": true, "unlimited": false, "balance": "20"}
            })))
            .expect(if enabled { 1 } else { 0 })
            .mount(&server)
            .await;
        Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "error": {"type": "usage_limit_reached", "message": "usage limit reached", "resets_at": 1_900_000_000}
        })))
        .expect(1)
        .mount(&server)
        .await;
        let mut stream = provider_with_base_url(&store, server.uri())
            .execute(
                planned_request("openai", http_generate_operation()),
                context("req_usage_limit_credits", CancellationToken::new()),
            )
            .await
            .expect("provider stream");
        let failure = loop {
            match stream.next().await {
                Some(Ok(_)) => {}
                Some(Err(error)) => break error,
                None => panic!("quota failure must reach the caller"),
            }
        };
        assert_eq!(failure.kind(), ProviderErrorKind::QuotaExhausted);
        assert!(
            store
                .account(account_id)
                .expect("account")
                .quota()
                .is_exhausted()
        );

        if !enabled {
            tokio::time::sleep(Duration::from_millis(3100)).await;
            assert!(store.account(account_id).unwrap().quota().is_exhausted());
            assert!(stream.next().await.is_none());
            server.verify().await;
            continue;
        }
        timeout(Duration::from_secs(5), async {
            while store
                .account(account_id)
                .expect("account")
                .quota()
                .is_exhausted()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("credits restore access after background refresh");
        assert!(stream.next().await.is_none());
        let account = store.account(account_id).expect("recovered account");
        assert_eq!(account.quota().access(), QuotaAccessState::Allowed);
        assert_eq!(account.credential_state(), CredentialState::Ready);
        let quota = store.quota_json(account_id).expect("persisted credits");
        assert_eq!(quota.pointer("/credits/has_credits"), Some(&json!(true)));
        assert_eq!(
            quota.pointer("/rate_limits_by_limit_id/codex/primary_window/used_percent"),
            Some(&json!(100))
        );
        assert!(quota.get("_quota_recovery").is_none());
        server.verify().await;
    }
}

#[tokio::test]
async fn capacity_http_and_websocket_opening_rejections_use_bounded_business_retry() {
    for use_websocket in [false, true] {
        for status in [400, 429, 503] {
            let store = Arc::new(MemoryAccountStore::default());
            let account_id = "acct_provider_contract";
            create_account(&store, account_id).await;
            let server = MockServer::start().await;
            let body = json!({"error": {
                "code": match status {
                    429 => Some("slow_down"),
                    503 => Some("server_is_overloaded"),
                    _ => None,
                },
                "type": "server_error",
                "message": "Selected model is at capacity. Please try a different model.",
                "extension": {"preserved": true}
            }});
            Mock::given(method(if use_websocket { "GET" } else { "POST" }))
                .and(path("/codex/responses"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("retry-after", "129600")
                        .set_body_json(body.clone()),
                )
                .expect(1)
                .mount(&server)
                .await;
            let operation = if use_websocket {
                generate_operation()
            } else {
                http_generate_operation()
            };
            let mut stream = provider_with_base_url(&store, server.uri())
                .execute(
                    planned_request("openai", operation),
                    context("req_capacity", CancellationToken::new()),
                )
                .await
                .expect("prepare stream");
            let error = loop {
                match stream.next().await {
                    Some(Ok(_)) => {}
                    Some(Err(error)) => break error,
                    None => panic!("expected capacity rejection"),
                }
            };
            assert_eq!(error.kind(), ProviderErrorKind::UpstreamCapacityUnavailable);
            assert_eq!(error.diagnostic().unwrap().as_str(), "上游模型容量不足");
            assert_eq!(error.upstream_status(), Some(status));
            assert!(error.replay_is_safe());
            assert_eq!(error.retry_after(), Some(Duration::from_secs(129600)));
            assert!(
                matches!(error.pre_delivery_retry(), Some(PreDeliveryRetry::SameAccountTransientRetry {
                    initial_delay,
                    max_delay,
                    jitter,
                    policy: gateway_core::error::TransientRetryPolicy::RetryThenRotateAccount,
                    on_limit: gateway_core::error::RetryAfterLimitPolicy::UseOverloadAction,
                }) if initial_delay == Duration::from_millis(500)
                    && max_delay == Duration::from_secs(8)
                    && jitter.is_zero())
            );
            assert!(provider_openai::openai_failure_affects_account_score(
                &error
            ));
            assert_eq!(
                serde_json::from_str::<Value>(
                    error.raw_upstream_error().expect("original error").as_str()
                )
                .expect("JSON"),
                body
            );
            let response = error
                .client_visible_upstream_response()
                .expect("client response");
            assert_eq!(response.status(), status);
            assert_eq!(response.body().as_ref(), body.to_string().as_bytes());
            let account = store.account(account_id).expect("account");
            assert_eq!(account.quota().access(), QuotaAccessState::Unknown);
            assert_eq!(account.credential_state(), CredentialState::Ready);
        }
    }
}

#[tokio::test]
async fn request_rejections_should_not_retry_or_cool_down_entire_accounts() {
    use gateway_core::provider_ports::ProviderCooldownPort as _;
    use provider_openai::credential::ResponsesTransport;
    for (use_websocket, (code, error_type, expected_kind)) in
        [false, true].into_iter().flat_map(|websocket| {
            [
                (
                    "flex_unavailable",
                    "resource_unavailable",
                    ProviderErrorKind::Unavailable,
                ),
                (
                    "turn_rate_limit_exceeded",
                    "rate_limit_error",
                    ProviderErrorKind::RateLimited,
                ),
                (
                    "tool_rate_limit_exceeded",
                    "rate_limit_error",
                    ProviderErrorKind::RateLimited,
                ),
                (
                    "api_key_spend_limit_exceeded",
                    "insufficient_quota",
                    ProviderErrorKind::QuotaExhausted,
                ),
                (
                    "project_spend_limit_exceeded",
                    "insufficient_quota",
                    ProviderErrorKind::QuotaExhausted,
                ),
                (
                    "organization_spend_limit_exceeded",
                    "insufficient_quota",
                    ProviderErrorKind::QuotaExhausted,
                ),
            ]
            .map(|case| (websocket, case))
        })
    {
        let store = Arc::new(MemoryAccountStore::default());
        let account_id = "acct_provider_contract";
        let cooldowns = Arc::new(MemoryCooldownPort::new());
        let server = MockServer::start().await;
        let spend_limit = expected_kind == ProviderErrorKind::QuotaExhausted;
        let endpoint = if spend_limit {
            let transport = if use_websocket {
                ResponsesTransport::PreferWebsocket
            } else {
                ResponsesTransport::Http
            };
            store
                .seed_api_key(account_id, server.uri(), transport)
                .await;
            "/responses"
        } else {
            create_account(&store, account_id).await;
            "/codex/responses"
        };
        let body =
            json!({"error":{"type":error_type,"code":code,"message":"Retry this request later."}});
        Mock::given(method(if use_websocket { "GET" } else { "POST" }))
            .and(path(endpoint))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "300")
                    .set_body_json(&body),
            )
            .expect(1)
            .mount(&server)
            .await;
        let operation = if use_websocket {
            generate_operation()
        } else {
            http_generate_operation()
        };
        let (provider, _) = provider_with_cooldowns(&store, server.uri(), Arc::clone(&cooldowns));
        let mut stream = provider
            .execute(
                planned_request("openai", operation),
                context("req_terminal_rejection", CancellationToken::new()),
            )
            .await
            .unwrap();
        let error = loop {
            match stream.next().await {
                Some(Ok(_)) => {}
                Some(Err(error)) => break error,
                None => panic!("expected request rejection"),
            }
        };
        assert_eq!(error.kind(), expected_kind);
        assert_eq!(error.upstream_code().map(|code| code.as_str()), Some(code));
        assert_eq!(error.retry_after(), Some(Duration::from_secs(300)));
        assert!(!error.replay_is_safe());
        assert!(error.pre_delivery_retry().is_none());
        assert!(error.retry_is_prohibited());
        assert!(!provider_openai::openai_failure_affects_account_score(
            &error
        ));
        let response = error.client_visible_upstream_response().unwrap();
        assert_eq!(response.status(), 429);
        assert_eq!(response.body().as_ref(), body.to_string().as_bytes());
        assert!(
            response.headers().iter().any(|header| {
                header.name() == "retry-after" && header.value().as_ref() == b"300"
            })
        );
        let account = store.account(account_id).unwrap();
        assert_eq!(account.credential_state(), CredentialState::Ready);
        assert_eq!(
            account.quota().access(),
            if spend_limit {
                QuotaAccessState::Exhausted
            } else {
                QuotaAccessState::Unknown
            }
        );
        assert!(cooldowns.read(account.id()).await.unwrap().is_none());
        let scope = gateway_core::provider_ports::ProviderCooldownScope::upstream_model(
            gateway_core::routing::UpstreamModelId::new("gpt-5.4").unwrap(),
        );
        let model_cooldown = cooldowns.read_scoped(account.id(), &scope).await.unwrap();
        assert_eq!(model_cooldown.is_some(), code == "turn_rate_limit_exceeded");
        if let Some(cooldown) = model_cooldown {
            assert_eq!(cooldown.rate_limited_until(), Some(cooldown.until()));
            let remaining = cooldown.until().duration_since(SystemTime::now()).unwrap();
            assert!(remaining > Duration::from_secs(295) && remaining <= Duration::from_secs(300));
        }
    }
}

#[tokio::test]
async fn search_tool_rate_limit_passes_through_without_cooling_down_account() {
    use gateway_core::provider_ports::ProviderCooldownPort as _;
    let store = Arc::new(MemoryAccountStore::default());
    let account_id = "acct_provider_contract";
    create_account(&store, account_id).await;
    let cooldowns = Arc::new(MemoryCooldownPort::new());
    let server = MockServer::start().await;
    let body = json!({
        "error": {
            "message": "You've exceeded the rate limit for the 'web_search_image' tool. Please try again after 60.3943 seconds.",
            "type": "rate_limit_error",
            "param": "tools",
            "code": "tool_rate_limit_exceeded"
        }
    });
    Mock::given(method("POST"))
        .and(path("/codex/alpha/search"))
        .respond_with(ResponseTemplate::new(429).set_body_json(&body))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(CAPTURE_COMPLETED_SSE, "text/event-stream"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let (provider, _) = provider_with_cooldowns(&store, server.uri(), Arc::clone(&cooldowns));
    let search_req = planned_provider_endpoint_request(
        "openai",
        Operation::Search(StandaloneSearchRequest::from_raw_json(
            RawJsonPayload::new(
                "openai",
                Bytes::from_static(
                    br#"{"model":"gpt-6.3-astra","commands":{"image_query":[{"q":"ref"}]}}"#,
                ),
            )
            .unwrap(),
        )),
    );
    let mut stream = Arc::clone(&provider)
        .execute(
            search_req,
            context("req_search_tool_429", CancellationToken::new()),
        )
        .await
        .unwrap();
    let error = loop {
        match stream.next().await {
            Some(Ok(_)) => {}
            Some(Err(error)) => break error,
            None => panic!("expected tool rate limit error"),
        }
    };
    assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
    assert_eq!(
        error.upstream_code().map(|code| code.as_str()),
        Some("tool_rate_limit_exceeded")
    );
    assert!(error.retry_after().is_none());
    assert!(!error.replay_is_safe());
    assert!(error.retry_is_prohibited());
    assert!(!provider_openai::openai_failure_affects_account_score(
        &error
    ));
    let response = error.client_visible_upstream_response().unwrap();
    assert_eq!(response.status(), 429);
    assert_eq!(response.body().as_ref(), body.to_string().as_bytes());
    let account = store.account(account_id).unwrap();
    assert_eq!(account.credential_state(), CredentialState::Ready);
    assert!(cooldowns.read(account.id()).await.unwrap().is_none());

    // 紧随其后的正常对话请求必须能立即复用同一账号，不被 60 秒冷却拦下
    let mut follow_up = provider
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_after_search_tool_429", CancellationToken::new()),
        )
        .await
        .unwrap();
    while let Some(event) = follow_up.next().await {
        event.unwrap();
    }
}

fn capacity_websocket_operation() -> Operation {
    let payload = ProtocolPayload::json_object(
        "openai",
        Map::from_iter([
            ("model".to_owned(), json!("gpt-5.4")),
            ("input".to_owned(), json!("hello")),
            ("store".to_owned(), json!(false)),
            ("session_id".to_owned(), json!("capacity-feedback-session")),
        ]),
    )
    .expect("WebSocket payload")
    .with_context(Map::from_iter([(
        "downstream_websocket_connection_id".to_owned(),
        json!("ws_capacity_feedback"),
    )]));
    Operation::Generate(
        GenerateRequest::from_protocol_payload(payload).with_provider_session_state(
            ProviderSessionState::new(
                "openai",
                Map::from_iter([
                    ("account_id".to_owned(), json!("acct_provider_contract")),
                    (
                        "conversation_id".to_owned(),
                        json!("capacity-feedback-session"),
                    ),
                    ("continuation_scope".to_owned(), json!("persisted")),
                ]),
            )
            .expect("WebSocket session scope"),
        ),
    )
}

fn provider_with_cooldowns(
    store: &Arc<MemoryAccountStore>,
    base_url: String,
    cooldowns: Arc<MemoryCooldownPort>,
) -> (Arc<CodexProvider>, Arc<CodexWebSocketPool>) {
    let (provider, _, pool, _) = provider_and_quota_with_runtime_ports(
        store,
        Arc::new(MemorySessionAffinity::default()),
        base_url,
        Arc::new(TestLeaseCoordinator::default()),
        0,
        cooldowns,
        crate::support::runtime_policy(),
    );
    (provider, pool)
}

#[tokio::test]
async fn http_and_websocket_rejections_preserve_original_protection_fields() {
    for websocket in [false, true] {
        for (status, code) in [
            (400, "invalid_prompt"),
            (429, "slow_down"),
            (503, "server_is_overloaded"),
            (500, "server_error"),
        ] {
            let store = Arc::new(MemoryAccountStore::default());
            create_account(&store, "acct_provider_contract").await;
            let server = MockServer::start().await;
            Mock::given(method(if websocket { "GET" } else { "POST" }))
                .and(path("/codex/responses"))
                .respond_with(
                    ResponseTemplate::new(status).set_body_json(json!({"error": {
                        "code": code, "type": "explicit_type", "message": "original message"
                    }})),
                )
                .expect(1)
                .mount(&server)
                .await;
            let (provider, pool) =
                provider_with_cooldowns(&store, server.uri(), Arc::new(MemoryCooldownPort::new()));
            let operation = if websocket {
                capacity_websocket_operation()
            } else {
                http_generate_operation()
            };
            let mut stream = provider
                .execute(
                    planned_request("openai", operation),
                    context("req_original_fields", CancellationToken::new()),
                )
                .await
                .expect("attempt");
            assert_eq!(
                stream.metadata().credential_revision(),
                Some(store.account("acct_provider_contract").unwrap().revision())
            );
            let error = loop {
                match stream.next().await {
                    Some(Ok(_)) => {}
                    Some(Err(error)) => break error,
                    None => panic!("upstream rejection"),
                }
            };
            assert_eq!(
                error.upstream_failure_fields(),
                Some(&gateway_core::upstream::UpstreamFailureFields {
                    status: Some(status),
                    code: Some(code.to_owned()),
                    error_type: Some("explicit_type".to_owned()),
                    message: Some("original message".to_owned()),
                })
            );
            drop(stream);
            pool.shutdown().await;
        }
    }
}

#[tokio::test]
async fn local_websocket_connection_cancellation_has_no_upstream_failure_fields() {
    let store = Arc::new(MemoryAccountStore::default());
    let account_id = "acct_provider_contract";
    create_account(&store, account_id).await;
    let cooldowns = Arc::new(MemoryCooldownPort::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let base_url = format!("http://{}", listener.local_addr().expect("address"));
    let (provider, pool) = provider_with_cooldowns(&store, base_url, Arc::clone(&cooldowns));
    let operation = capacity_websocket_operation();
    let mut stream = provider
        .execute(
            planned_request("openai", operation),
            context("req_capacity_local", CancellationToken::new()),
        )
        .await
        .expect("prepare WebSocket attempt");
    let attempt = tokio::spawn(async move {
        loop {
            match stream.next().await {
                Some(Ok(_)) => {}
                Some(Err(error)) => break error,
                None => panic!("cancelled opening must fail"),
            }
        }
    });
    let (mut opening, _) = timeout(Duration::from_secs(5), listener.accept())
        .await
        .expect("opening deadline")
        .expect("opening");
    read_http_request(&mut opening).await;
    // 复现账号更新驱逐正在建连的连接，未收到任何上游容量拒绝
    pool.evict_account(account_id).await;
    let error = timeout(Duration::from_secs(5), attempt)
        .await
        .expect("cancelled attempt deadline")
        .expect("attempt task");
    assert_eq!(error.kind(), ProviderErrorKind::Unavailable);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert_eq!(
        error.diagnostic().and_then(|diagnostic| diagnostic.code()),
        Some("shared_connect_failed")
    );
    assert!(error.upstream_failure_fields().is_none());
    pool.shutdown().await;
}

#[tokio::test]
async fn websocket_usage_limit_rejection_preserves_quota_state_for_account_rotation() {
    let store = Arc::new(MemoryAccountStore::default());
    let account_id = "acct_provider_contract";
    create_account(&store, account_id).await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/codex/responses"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "129600")
            .set_body_json(json!({"error": {"type": "usage_limit_reached", "message": "limit reached", "resets_at": 1_900_000_000}})))
        .expect(1).mount(&server).await;
    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", generate_operation()),
            context("req_ws_quota", CancellationToken::new()),
        )
        .await
        .expect("prepare stream");
    let error = loop {
        match stream.next().await {
            Some(Ok(_)) => {}
            Some(Err(error)) => break error,
            None => panic!("expected quota rejection"),
        }
    };
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert!(error.replay_is_safe());
    assert_eq!(error.pre_delivery_retry(), None);
    assert_eq!(error.retry_after(), Some(Duration::from_secs(129_600)));
    assert_eq!(error.kind(), ProviderErrorKind::QuotaExhausted);
    assert_eq!(
        store.account(account_id).expect("account").quota().access(),
        QuotaAccessState::Exhausted
    );
}

#[tokio::test]
async fn bare_sse_error_without_status_preserves_request_and_capacity_classification() {
    for (detail, expected_kind) in [
        (
            json!({"type":"invalid_request_error","code":null,"param":"input",
                "message":"Response input messages must contain the word 'json' in some form to use 'text.format' of type 'json_object'."}),
            ProviderErrorKind::InvalidRequest,
        ),
        (
            json!({"type":"server_error","message":"An internal server error occurred."}),
            ProviderErrorKind::Unavailable,
        ),
        (
            json!({"type":"invalid_request_error","code":"server_is_overloaded","message":"overloaded"}),
            ProviderErrorKind::UpstreamCapacityUnavailable,
        ),
    ] {
        let frame = json!({"type":"error","error":detail});
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/codex/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!("event: error\ndata: {frame}\n\n"),
                "text/event-stream",
            ))
            .expect(1)
            .mount(&server)
            .await;
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_provider_contract").await;
        let mut stream = provider_with_base_url(&store, server.uri())
            .execute(
                planned_request("openai", http_generate_operation()),
                context("req_bare_sse_error", CancellationToken::new()),
            )
            .await
            .unwrap();
        let (mut events, mut error) = precommit::stream_failure(&mut stream).await;
        assert_eq!(error.kind(), expected_kind, "{frame}");
        assert_eq!(error.upstream_status(), None);
        if expected_kind == ProviderErrorKind::InvalidRequest {
            assert!(error.retry_is_prohibited());
            let visible = error.client_visible_upstream_error().unwrap();
            assert_eq!(visible.error_type(), Some("invalid_request_error"));
            assert_eq!(Some(visible.message()), frame["error"]["message"].as_str());
        }
        events.extend(error.take_atomic_client_events());
        assert_eq!(events.last().unwrap().wire_event().unwrap().data(), &frame);
    }
}

#[tokio::test]
async fn stream_failures_preserve_error_fields_independent_of_retry_classification() {
    for (use_websocket, (code, message, expected_kind, scored)) in
        [false, true].into_iter().flat_map(|websocket| {
            [
                (
                    "server_is_overloaded",
                    "Selected model is at capacity. Please try a different model.",
                    ProviderErrorKind::UpstreamCapacityUnavailable,
                    true,
                ),
                (
                    "slow_down",
                    "slow_down",
                    ProviderErrorKind::UpstreamCapacityUnavailable,
                    true,
                ),
                (
                    "flex_unavailable",
                    "Flex capacity unavailable.",
                    ProviderErrorKind::Unavailable,
                    false,
                ),
                (
                    "turn_rate_limit_exceeded",
                    "Retry this turn later.",
                    ProviderErrorKind::RateLimited,
                    false,
                ),
                (
                    "project_spend_limit_exceeded",
                    "Project spending limit reached.",
                    ProviderErrorKind::QuotaExhausted,
                    false,
                ),
                (
                    "organization_spend_limit_exceeded",
                    "Organization spending limit reached.",
                    ProviderErrorKind::QuotaExhausted,
                    false,
                ),
                (
                    "unsupported_parameter",
                    "Hosted tool 'web_search' requires authorization and metering that are not supported by rustponsesapi.",
                    ProviderErrorKind::InvalidRequest,
                    false,
                ),
                (
                    "invalid_prompt",
                    "Invalid prompt: we've limited access to this content for safety reasons.",
                    ProviderErrorKind::InvalidRequest,
                    false,
                ),
                (
                    "server_error",
                    "An internal server error occurred.",
                    ProviderErrorKind::Unavailable,
                    true,
                ),
                (
                    "unknown_error",
                    "Unrecognized upstream failure.",
                    ProviderErrorKind::Unavailable,
                    false,
                ),
            ]
            .map(|case| (websocket, case))
        })
    {
        for semantic_output in [false, true] {
            let store = Arc::new(MemoryAccountStore::default());
            create_account(&store, "acct_provider_contract").await;
            let cooldowns = Arc::new(MemoryCooldownPort::new());
            let mut events = vec![
                json!({"type": "response.created", "response": {"id": "resp_capacity", "model": "gpt-5.4"}}),
            ];
            if semantic_output {
                events.push(json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": "hello"}));
            }
            let mut original = json!({"type": "response.failed", "response": {"id": "resp_capacity", "error": {"code": code, "message": message}}});
            if code == "unsupported_parameter" {
                original = json!({"type":"error","status":400,"error":{
                    "type":"invalid_request_error","code":code,"message":message,"param":"tools"
                }});
            }
            if code == "organization_spend_limit_exceeded" {
                original = json!({"type":"error","error":{"code":code,"message":message,"headers":{"retry-after":"7"}}});
            } else if code == "turn_rate_limit_exceeded" || expected_kind == ProviderErrorKind::QuotaExhausted {
                original["response"]["error"]["headers"] = json!({"retry-after": "7"});
            }
            let expected_status = original["status"]
                .as_u64()
                .map(|status| u16::try_from(status).expect("valid upstream status"));
            let expected_error_type = original.get("error").unwrap_or(&original["response"]["error"])
                ["type"]
                .as_str()
                .map(str::to_owned);
            events.push(original.clone());
            let (base_url, _http_server, websocket_server) = if use_websocket {
                let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
                let base_url = format!("http://{}", listener.local_addr().expect("address"));
                let server = tokio::spawn(async move {
                    let (socket, _) = listener.accept().await.expect("accept WebSocket");
                    let mut websocket = accept_codex_test_websocket(socket).await;
                    websocket.next().await.expect("request").expect("frame");
                    for event in events {
                        websocket
                            .send(Message::Text(event.to_string().into()))
                            .await
                            .expect("response");
                    }
                });
                (base_url, None, Some(server))
            } else {
                let server = MockServer::start().await;
                let frames = events
                    .iter()
                    .map(|event| {
                        format!(
                            "event: {}\ndata: {event}\n\n",
                            event["type"].as_str().expect("type")
                        )
                    })
                    .collect::<String>();
                Mock::given(method("POST"))
                    .and(path("/codex/responses"))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_raw(frames, "text/event-stream"),
                    )
                    .expect(1)
                    .mount(&server)
                    .await;
                (server.uri(), Some(server), None)
            };
            let operation = if use_websocket {
                generate_operation()
            } else {
                http_generate_operation()
            };
            let (provider, pool) =
                provider_with_cooldowns(&store, base_url, Arc::clone(&cooldowns));
            let mut stream = provider
                .execute(
                    planned_request("openai", operation),
                    context("req_capacity_stream", CancellationToken::new()),
                )
                .await
                .expect("prepare stream");
            let mut client_events = Vec::new();
            let mut error = loop {
                match stream.next().await {
                    Some(Ok(event)) => {
                        if event.has_client_event() {
                            client_events.push(event);
                        }
                    }
                    Some(Err(error)) => break error,
                    None => panic!("expected upstream failure"),
                }
            };
            assert!(error.continuation_recovery_disposition().is_none());
            let capacity = expected_kind == ProviderErrorKind::UpstreamCapacityUnavailable;
            assert_eq!(
                error.kind(),
                expected_kind,
                "unexpected error for {code}, websocket={use_websocket}, semantic_output={semantic_output}: {error:?}"
            );
            assert_eq!(error.replay_is_safe(), capacity && !semantic_output);
            assert_eq!(error.upstream_status(), expected_status);
            if code == "turn_rate_limit_exceeded" || expected_kind == ProviderErrorKind::QuotaExhausted {
                assert!(error.retry_is_prohibited());
                assert_eq!(error.retry_after(), Some(Duration::from_secs(7)));
            }
            if code == "turn_rate_limit_exceeded" {
                use gateway_core::provider_ports::{ProviderCooldownPort as _, ProviderCooldownScope};
                let account = store.account("acct_provider_contract").unwrap();
                let scope = ProviderCooldownScope::upstream_model(gateway_core::routing::UpstreamModelId::new("gpt-5.4").unwrap());
                let cooldown = cooldowns.read_scoped(account.id(), &scope).await.unwrap().expect("model cooldown");
                let remaining = cooldown.until().duration_since(SystemTime::now()).unwrap();
                assert!(remaining > Duration::from_secs(5) && remaining <= Duration::from_secs(7));
                assert!(cooldowns.read(account.id()).await.unwrap().is_none());
            }
            if expected_kind == ProviderErrorKind::QuotaExhausted {
                assert_eq!(store.account("acct_provider_contract").unwrap().quota().access(), QuotaAccessState::Exhausted);
            }
            assert_eq!(
                error.pre_delivery_retry().is_some(),
                capacity && !semantic_output
            );
            assert_eq!(
                provider_openai::openai_failure_affects_account_score(&error),
                scored
            );
            assert_eq!(
                error.upstream_failure_fields(),
                Some(&gateway_core::upstream::UpstreamFailureFields {
                    status: expected_status,
                    code: Some(code.to_owned()),
                    error_type: expected_error_type,
                    message: Some(message.to_owned()),
                })
            );
            assert_eq!(
                serde_json::from_str::<Value>(
                    error.raw_upstream_error().expect("raw error").as_str()
                )
                .expect("JSON"),
                original
            );
            if !semantic_output {
                assert!(
                    client_events
                        .iter()
                        .all(|event| event.is_replayable_prelude())
                );
            }
            client_events.extend(error.take_atomic_client_events());
            let wire = client_events
                .last()
                .and_then(|event| event.wire_event())
                .expect("failure wire");
            assert_eq!(wire.data(), &original);
            if let Some(server) = websocket_server {
                server.await.expect("server");
            }
            pool.shutdown().await;
        }
    }
}

#[tokio::test]
async fn ordinary_request_forwards_created_and_preserves_later_rotation() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_first_event_latency").await;
    let (base_url, release, first_chunk_sent, server) = paused_chunked_sse_server(
        concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_first_event\",\"model\":\"gpt-5.4\",\"status\":\"in_progress\"}}\n\n"
        )
        .to_owned(),
        concat!(
            "event: response.failed\n",
            "data: {\"type\":\"response.failed\",\"status_code\":429,\"response\":{\"id\":\"resp_first_event\",\"status\":\"failed\",\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"later failure\"}}}\n\n"
        )
        .to_owned(),
    )
    .await;
    let mut stream = provider_with_base_url(&store, base_url)
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_first_event_latency", CancellationToken::new()),
        )
        .await
        .expect("prepare provider stream");

    let created = timeout(
        Duration::from_secs(1),
        precommit::next_client_event(&mut stream),
    )
    .await
    .expect("created must arrive before the next upstream chunk");
    assert_eq!(
        created.wire_event().unwrap().event_type(),
        Some("response.created")
    );
    assert!(created.is_replayable_prelude());
    first_chunk_sent.await.expect("first chunk sent");

    release.send(()).expect("release second upstream chunk");
    let mut failure = loop {
        let next = timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("later failure must arrive after release")
            .expect("provider stream must return typed failure");
        match next {
            Ok(event) => assert!(
                !event.has_client_event(),
                "failure attempt leaked downstream"
            ),
            Err(error) => break error,
        }
    };

    assert!(failure.replay_is_safe());
    assert_eq!(
        failure
            .take_atomic_client_events()
            .iter()
            .filter_map(|event| event.wire_event()?.event_type())
            .collect::<Vec<_>>(),
        vec!["response.failed"]
    );
    server.await.expect("chunked SSE server");
}

#[tokio::test]
async fn ordinary_request_forwards_structural_events_before_upstream_finishes() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_bounded_replay_grace").await;
    let (base_url, release, _first_chunk_sent, server) = paused_chunked_sse_server(
        concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_bounded_grace\",\"model\":\"gpt-5.4\",\"status\":\"in_progress\"}}\n\n"
        )
        .to_owned(),
        String::new(),
    )
    .await;
    let mut stream = provider_with_base_url(&store, base_url)
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_bounded_replay_grace", CancellationToken::new()),
        )
        .await
        .expect("prepare provider stream");

    let created = timeout(
        Duration::from_secs(1),
        precommit::next_client_event(&mut stream),
    )
    .await
    .unwrap();
    assert_eq!(
        created.wire_event().unwrap().event_type(),
        Some("response.created")
    );
    assert!(created.is_replayable_prelude());
    release.send(()).expect("finish upstream response");
    let events = stream.collect::<Vec<_>>().await;
    assert!(
        events
            .iter()
            .all(|event| !event.as_ref().unwrap().has_client_event())
    );
    server.await.expect("chunked SSE server");
}

#[tokio::test]
async fn continuation_forwards_created_before_semantic_output() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_continuation_prefetch").await;
    let (base_url, release, first_chunk_sent, server) = paused_chunked_sse_server(
        concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_continuation\",\"model\":\"gpt-5.4\",\"status\":\"in_progress\"}}\n\n"
        )
        .to_owned(),
        concat!(
            "event: response.content_part.added\n",
            "data: {\"type\":\"response.content_part.added\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\"}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"hello\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_continuation\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n"
        )
        .to_owned(),
    )
    .await;
    let mut stream = provider_with_base_url(&store, base_url)
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_continuation_prefetch", CancellationToken::new())
                .with_continuation_attempt(ContinuationAttempt::Native),
        )
        .await
        .expect("prepare provider stream");

    let created = timeout(
        Duration::from_secs(1),
        precommit::next_client_event(&mut stream),
    )
    .await
    .expect("created must arrive before the next upstream chunk");
    assert_eq!(
        created.wire_event().unwrap().event_type(),
        Some("response.created")
    );
    assert!(created.is_replayable_prelude());
    first_chunk_sent.await.expect("first chunk sent");

    release.send(()).expect("release semantic output chunk");
    let first_event = loop {
        let next = timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("semantic output arrives after release")
            .expect("provider stream must stay open")
            .expect("provider event");
        if next.has_client_event() {
            break next;
        }
    };
    assert_eq!(
        first_event.wire_event().and_then(|wire| wire.event_type()),
        Some("response.content_part.added")
    );
    while let Some(event) = stream.next().await {
        event.expect("continuation response must complete");
    }
    server.await.expect("chunked SSE server");
}

#[tokio::test]
async fn bare_response_failed_should_remain_an_atomic_replay_safe_failure() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_bare_atomic_failure").await;
    let (base_url, release, _first_chunk_sent, server) = paused_chunked_sse_server(
        concat!(
            "event: response.failed\n",
            "data: {\"type\":\"response.failed\",\"status_code\":429,\"response\":{\"id\":\"resp_bare_failure\",\"status\":\"failed\",\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"bare failure\"}}}\n\n"
        )
        .to_owned(),
        String::new(),
    )
    .await;
    let mut stream = provider_with_base_url(&store, base_url)
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_bare_atomic_failure", CancellationToken::new()),
        )
        .await
        .expect("prepare provider stream");
    let mut visible_before_error = 0;
    let mut failure = loop {
        match stream.next().await {
            Some(Ok(event)) => visible_before_error += usize::from(event.has_client_event()),
            Some(Err(error)) => break error,
            None => panic!("bare response.failed must produce a typed failure"),
        }
    };

    assert_eq!(visible_before_error, 0);
    assert!(failure.replay_is_safe());
    let events = failure.take_atomic_client_events();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].wire_event().and_then(|wire| wire.event_type()),
        Some("response.failed")
    );
    assert!(events[0]
        .canonical_facts()
        .iter()
        .any(|event| matches!(event, GatewayEvent::Started(meta) if meta.response_id() == "resp_bare_failure")));
    let _ = release.send(());
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn same_account_previous_response_not_found_should_remain_client_visible() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_client_history").await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(concat!(
                    "event: response.failed\n",
                    "data: {\"type\":\"response.failed\",\"status_code\":400,\"response\":{\"id\":\"resp_history_missing\",\"status\":\"failed\",\"error\":{\"code\":\"previous_response_not_found\",\"message\":\"Previous response was not found. Retrying the full request.\"}}}\n\n"
                )),
        )
        .expect(1)
        .mount(&server)
        .await;
    let payload = ProtocolPayload::json_object(
        "openai",
        Map::from_iter([
            ("model".to_owned(), json!("gpt-5.4")),
            (
                "input".to_owned(),
                json!([{"role": "user", "content": "delta"}]),
            ),
            (
                "previous_response_id".to_owned(),
                json!("missing-previous-response"),
            ),
        ]),
    )
    .expect("OpenAI payload")
    .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))]));
    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request(
                "openai",
                Operation::Generate(GenerateRequest::from_protocol_payload(payload)),
            ),
            context_with_state_owner("req_history_missing", "acct_client_history"),
        )
        .await
        .expect("prepare missing-history stream");
    let mut failure = loop {
        match stream.next().await {
            Some(Ok(_)) => {}
            Some(Err(error)) => break error,
            None => panic!("previous_response_not_found must produce a typed failure"),
        }
    };

    assert_eq!(
        failure.kind(),
        ProviderErrorKind::ContinuationRecoveryRequired
    );
    assert_eq!(
        failure.continuation_failure(),
        Some(ContinuationFailure::HistoryUnavailable)
    );
    assert!(!failure.replay_is_safe());
    assert_eq!(
        failure
            .upstream_code()
            .map(gateway_core::error::OpaqueUpstreamValue::as_str),
        Some("previous_response_not_found")
    );
    let events = failure.take_atomic_client_events();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].wire_event().and_then(|wire| wire.event_type()),
        Some("response.failed")
    );
}

#[tokio::test]
async fn exact_websocket_busy_then_replay_scope_relaxation_is_rejected_before_send() {
    const ACCOUNT_ID: &str = "acct_websocket_busy_replay";
    const CONVERSATION_ID: &str = "conversation-websocket-busy-replay";
    const CLIENT_PREVIOUS_RESPONSE_ID: &str = "client-resp-busy-seed";
    const UPSTREAM_PREVIOUS_RESPONSE_ID: &str = "resp_busy_seed";

    fn operation(
        previous_response_id: Option<&str>,
        session_state: ProviderSessionState,
    ) -> Operation {
        let mut body = Map::from_iter([
            ("model".to_owned(), json!("gpt-5.4")),
            ("input".to_owned(), json!("hello")),
        ]);
        if let Some(previous_response_id) = previous_response_id {
            body.insert(
                "previous_response_id".to_owned(),
                json!(previous_response_id),
            );
        }
        Operation::Generate(
            GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object("openai", body).expect("OpenAI payload"),
            )
            .with_provider_session_state(session_state),
        )
    }

    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, ACCOUNT_ID).await;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind upstream listener");
    let base_url = format!(
        "http://{}",
        listener.local_addr().expect("listener address")
    );
    let (release_busy_sender, release_busy_receiver) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept WebSocket");
        let mut websocket = accept_codex_test_websocket(stream).await;

        let seed = websocket
            .next()
            .await
            .expect("seed request")
            .expect("valid seed request");
        let Message::Text(seed) = seed else {
            panic!("seed request must be text");
        };
        let seed: Value = serde_json::from_str(&seed).expect("seed request JSON");
        assert_eq!(seed.get("previous_response_id"), None);
        websocket
            .send(Message::Text(
                json!({
                    "type": "response.completed",
                    "response": {
                        "id": UPSTREAM_PREVIOUS_RESPONSE_ID,
                        "model": "gpt-5.4",
                        "status": "completed",
                        "output": [],
                        "usage": {
                            "input_tokens": 1,
                            "output_tokens": 1,
                            "total_tokens": 2
                        }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("complete seed request");

        let busy = websocket
            .next()
            .await
            .expect("busy continuation request")
            .expect("valid busy continuation request");
        let Message::Text(busy) = busy else {
            panic!("busy continuation request must be text");
        };
        let busy: Value = serde_json::from_str(&busy).expect("busy continuation JSON");
        assert_eq!(
            busy.get("previous_response_id").and_then(Value::as_str),
            Some(UPSTREAM_PREVIOUS_RESPONSE_ID)
        );
        websocket
            .send(Message::Text(
                json!({
                    "type": "response.output_text.delta",
                    "delta": "the exact WebSocket is busy"
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("send busy stream output");

        release_busy_receiver.await.expect("release busy stream");
        websocket
            .send(Message::Text(
                json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_busy_finished",
                        "model": "gpt-5.4",
                        "status": "completed",
                        "output": [],
                        "usage": {
                            "input_tokens": 1,
                            "output_tokens": 1,
                            "total_tokens": 2
                        }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("complete busy stream");
        assert!(
            timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "connection-local replay must not open another upstream connection"
        );
    });
    let provider = provider_with_base_url(&store, base_url);
    let initial_session_state = ProviderSessionState::new(
        "openai",
        Map::from_iter([
            ("account_id".to_owned(), json!(ACCOUNT_ID)),
            ("conversation_id".to_owned(), json!(CONVERSATION_ID)),
            ("continuation_scope".to_owned(), json!("connection_local")),
        ]),
    )
    .expect("initial provider session state");

    let mut seed = Arc::clone(&provider)
        .execute(
            planned_request("openai", operation(None, initial_session_state)),
            context("req_ws_busy_seed", CancellationToken::new()),
        )
        .await
        .expect("prepare seed stream");
    let mut session_state = None;
    while let Some(event) = seed.next().await {
        let event = event.expect("seed event");
        if let Some(update) = event.session_update() {
            session_state = Some(update.clone());
        }
    }
    let session_state = session_state.expect("seed session update");
    assert_eq!(
        session_state
            .payload()
            .get("continuation_scope")
            .and_then(Value::as_str),
        Some("connection_local")
    );

    let continuation = operation(Some(CLIENT_PREVIOUS_RESPONSE_ID), session_state);
    let mut busy = Arc::clone(&provider)
        .execute(
            planned_request("openai", continuation.clone()),
            pinned_continuation_context(
                "req_ws_busy_owner",
                ACCOUNT_ID,
                CLIENT_PREVIOUS_RESPONSE_ID,
                UPSTREAM_PREVIOUS_RESPONSE_ID,
                1,
                ContinuationAttempt::Native,
            ),
        )
        .await
        .expect("prepare busy continuation stream");
    loop {
        let event = busy
            .next()
            .await
            .expect("busy stream event")
            .expect("valid busy stream event");
        if event.has_client_event() {
            break;
        }
    }

    let mut exact = Arc::clone(&provider)
        .execute(
            planned_request("openai", continuation.clone()),
            pinned_continuation_context(
                "req_ws_busy_exact",
                ACCOUNT_ID,
                CLIENT_PREVIOUS_RESPONSE_ID,
                UPSTREAM_PREVIOUS_RESPONSE_ID,
                1,
                ContinuationAttempt::Native,
            ),
        )
        .await
        .expect("prepare competing exact continuation");
    let exact_error = loop {
        match exact.next().await {
            Some(Ok(_)) => {}
            Some(Err(error)) => break error,
            None => panic!("competing exact continuation must fail while its socket is busy"),
        }
    };
    assert_eq!(
        exact_error.kind(),
        ProviderErrorKind::ContinuationRecoveryRequired
    );
    assert_eq!(
        exact_error.continuation_failure(),
        Some(ContinuationFailure::Busy)
    );
    assert_eq!(
        exact_error.continuation_recovery_disposition(),
        Some(ContinuationRecoveryDisposition::ClientReplayRequired)
    );

    for (request_id, attempt_index, attempt) in [
        (
            "req_ws_busy_replay_owner",
            2,
            ContinuationAttempt::ReplayOwner,
        ),
        ("req_ws_busy_replay_any", 3, ContinuationAttempt::ReplayAny),
    ] {
        let result = Arc::clone(&provider)
            .execute(
                planned_request("openai", continuation.clone()),
                pinned_continuation_context(
                    request_id,
                    ACCOUNT_ID,
                    CLIENT_PREVIOUS_RESPONSE_ID,
                    UPSTREAM_PREVIOUS_RESPONSE_ID,
                    attempt_index,
                    attempt,
                ),
            )
            .await;
        let Err(replay_error) = result else {
            panic!("connection-local scope relaxation must fail before stream creation");
        };
        let detail = replay_error
            .client_visible_upstream_error()
            .expect("client-visible replay error");

        assert_eq!(
            (
                replay_error.kind(),
                replay_error.send_state(),
                replay_error.continuation_failure(),
                replay_error.continuation_recovery_disposition(),
                detail.code(),
                detail.error_type(),
                detail.message(),
            ),
            (
                ProviderErrorKind::ContinuationRecoveryRequired,
                UpstreamSendState::NotSent,
                Some(ContinuationFailure::HistoryUnavailable),
                Some(ContinuationRecoveryDisposition::ClientReplayRequired),
                Some("previous_response_not_found"),
                Some("invalid_request_error"),
                "Previous response was not found. Retrying the full request.",
            )
        );
    }

    release_busy_sender.send(()).expect("release busy stream");
    while busy
        .next()
        .await
        .transpose()
        .expect("busy stream event")
        .is_some()
    {}
    server.await.expect("upstream server");
}

#[tokio::test]
async fn large_continuation_prelude_is_delivered_before_eof_without_protocol_failure() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_prefetch_limit").await;
    let padding = "x".repeat(128 * 1024);
    let body = format!(
        "event: response.created\ndata: {}\n\n",
        json!({
            "type": "response.created",
            "response": {
                "id": "resp_prefetch_limit",
                "model": "gpt-5.4",
                "status": "in_progress",
                "padding": padding,
            }
        })
    );
    assert!(body.len() > 128 * 1024);
    let (base_url, release, _first_chunk_sent, server) =
        paused_chunked_sse_server(body.clone(), String::new()).await;
    let mut stream = provider_with_base_url(&store, base_url)
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_prefetch_limit", CancellationToken::new())
                .with_continuation_attempt(ContinuationAttempt::Native),
        )
        .await
        .expect("prepare provider stream");
    let visible = timeout(
        Duration::from_secs(1),
        precommit::next_client_event(&mut stream),
    )
    .await
    .expect("large prelude is delivered before EOF");
    release.send(()).expect("finish upstream response");

    assert_eq!(
        visible.wire_event().and_then(|wire| wire.event_type()),
        Some("response.created")
    );
    let mut wire = visible
        .wire_event()
        .unwrap()
        .raw_sse_frame()
        .unwrap()
        .to_vec();
    while let Some(event) = stream.next().await {
        if let Some(frame) = event
            .expect("clean upstream EOF cannot become a protocol failure")
            .wire_event()
            .and_then(|wire| wire.raw_sse_frame())
        {
            wire.extend_from_slice(frame);
        }
    }
    assert_eq!(wire, body.as_bytes());
    server.await.expect("chunked SSE server");
}

#[tokio::test]
async fn response_failed_after_semantic_output_is_exposed_and_not_replay_safe() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_semantic_failure").await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(concat!(
                    "event: response.created\n",
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_semantic_failure\",\"model\":\"gpt-5.4\",\"status\":\"in_progress\"}}\n\n",
                    "event: response.content_part.added\n",
                    "data: {\"type\":\"response.content_part.added\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\"}}\n\n",
                    "event: response.output_text.delta\n",
                    "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"hello\"}\n\n",
                    "event: response.failed\n",
                    "data: {\"type\":\"response.failed\",\"status_code\":429,\"response\":{\"id\":\"resp_semantic_failure\",\"status\":\"failed\",\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"failure after output\"}}}\n\n"
                )),
        )
        .mount(&server)
        .await;
    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_semantic_failure", CancellationToken::new()),
        )
        .await
        .expect("prepare provider stream");
    let mut wire_types = Vec::new();
    let failure = loop {
        match stream.next().await {
            Some(Ok(event)) => {
                if let Some(event_type) = event.wire_event().and_then(|wire| wire.event_type()) {
                    wire_types.push(event_type.to_owned());
                }
            }
            Some(Err(error)) => break error,
            None => panic!("response.failed must produce a typed failure"),
        }
    };

    assert_eq!(
        wire_types,
        vec![
            "response.created",
            "response.content_part.added",
            "response.output_text.delta",
            "response.failed"
        ]
    );
    assert!(!failure.replay_is_safe());
    assert!(!failure.has_atomic_client_events());
}

#[tokio::test]
async fn disabled_account_diagnostic_uses_upstream_without_persisting_account_state() {
    let store = Arc::new(MemoryAccountStore::default());
    let account_id = "acct_disabled_diagnostic";
    create_account(&store, account_id).await;
    let account = store.account(account_id).expect("test account");
    store
        .apply_quota_access(QuotaAccessChange {
            account_id: account.id().clone(),
            expected_revision: account.revision(),
            state: QuotaState::exhausted(QuotaEvidence::UsageLimitReached, SystemTime::now(), None),
        })
        .await
        .expect("seed quota-exhausted state");
    store
        .set_enabled(account.id(), false)
        .await
        .expect("disable test account");
    store.fail_provider_listing();

    let affinity = Arc::new(MemorySessionAffinity::default());
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .insert_header("x-codex-active-limit", "codex")
                .insert_header("x-codex-primary-used-percent", "100")
                .insert_header("x-codex-primary-window-minutes", "300")
                .insert_header("x-codex-primary-reset-at", "1900000000")
                .insert_header("x-codex-limit-reached", "true")
                .set_body_string(concat!(
                    "event: response.created\n",
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_disabled_diagnostic\",\"model\":\"gpt-5.4\"}}\n\n",
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_disabled_diagnostic\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n"
                )),
        )
        .mount(&server)
        .await;

    let mut stream =
        provider_with_affinity_and_base_url(&store, Arc::clone(&affinity), server.uri())
            .execute(
                planned_request("openai", http_generate_operation()),
                diagnostic_context("req_disabled_diagnostic", account_id),
            )
            .await
            .expect("disabled diagnostic should prepare a fixed-account stream");
    let mut completed = false;
    while let Some(event) = stream.next().await {
        let event = event.expect("disabled diagnostic upstream response");
        completed |= event
            .canonical_facts()
            .iter()
            .any(|event| matches!(event, GatewayEvent::Completed(_)));
    }

    assert!(completed);
    let account = store
        .account(account_id)
        .expect("disabled test account after test");
    assert!(!account.enabled());
    assert_eq!(account.quota().access(), QuotaAccessState::Exhausted);
    assert!(!store.has_quota(account_id));
    assert_eq!(affinity.binding_count(), 0);
}

#[tokio::test]
async fn quota_limited_account_diagnostic_uses_upstream() {
    let store = Arc::new(MemoryAccountStore::default());
    let account_id = "acct_quota_limited_diagnostic";
    create_account(&store, account_id).await;
    let account = store.account(account_id).expect("test account");
    let raw_quota = json!({
        "rate_limit": {
            "allowed": false,
            "limit_reached": true,
            "primary_window": {"used_percent": 100, "reset_at": 1_900_000_000}
        }
    });
    let observed_at = SystemTime::now();
    store
        .compare_and_swap_quota(QuotaObservation {
            merge_base: None,
            quota_pause: None,
            expected_connection: None,
            plan_type: None,
            account_id: account.id().clone(),
            expected_revision: account.revision(),
            quota: OpaqueProviderData::new(
                raw_quota
                    .as_object()
                    .expect("quota snapshot object")
                    .clone(),
            ),
            observed_at,
            state: QuotaState::exhausted(QuotaEvidence::ProviderDenied, observed_at, None),
        })
        .await
        .expect("seed quota-limited snapshot");

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(concat!(
                    "event: response.created\n",
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_quota_limited_diagnostic\",\"model\":\"gpt-5.4\"}}\n\n",
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_quota_limited_diagnostic\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n"
                )),
        )
        .expect(1)
        .mount(&server)
        .await;
    let (provider, quota) = provider_and_quota_with_affinity_and_base_url_and_leases(
        &store,
        Arc::new(MemorySessionAffinity::default()),
        server.uri(),
        Arc::new(TestLeaseCoordinator::default()),
        u32::try_from(DEFAULT_STREAM_MAX_RETRIES).expect("default retry budget fits u32"),
    );
    quota
        .prepare_scheduling(std::slice::from_ref(&account))
        .await;

    let mut stream = provider
        .execute(
            planned_request("openai", http_generate_operation()),
            diagnostic_context("req_quota_limited_diagnostic", account_id),
        )
        .await
        .expect("quota-limited diagnostic should prepare a fixed-account stream");
    let mut completed = false;
    while let Some(event) = stream.next().await {
        let event = event.expect("quota-limited diagnostic upstream response");
        completed |= event
            .canonical_facts()
            .iter()
            .any(|event| matches!(event, GatewayEvent::Completed(_)));
    }

    assert!(completed);
    let requests = server
        .received_requests()
        .await
        .expect("captured quota-limited diagnostic request");
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn successful_response_with_full_subscription_blocks_subsequent_requests() {
    let store = Arc::new(MemoryAccountStore::default());
    let account_id = "acct_success_exhausted";
    create_account(&store, account_id).await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .insert_header("x-codex-active-limit", "premium")
                .insert_header("x-codex-primary-used-percent", "100")
                .insert_header("x-codex-primary-window-minutes", "300")
                .insert_header("x-codex-primary-reset-at", "1900000000")
                .insert_header("x-codex-limit-reached", "true")
                .set_body_string(concat!(
                    "event: response.created\n",
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_success_exhausted\",\"model\":\"gpt-5.4\"}}\n\n",
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_success_exhausted\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"total_tokens\":2}}}\n\n"
                )),
        )
        .mount(&server)
        .await;

    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_success_exhausted", CancellationToken::new()),
        )
        .await
        .expect("prepare provider stream");
    let mut completed = false;
    while let Some(event) = stream.next().await {
        let event = event.expect("successful upstream response");
        completed |= event
            .canonical_facts()
            .iter()
            .any(|event| matches!(event, GatewayEvent::Completed(_)));
    }

    assert!(completed);
    assert_eq!(
        store
            .account(account_id)
            .expect("account after successful response")
            .quota()
            .access(),
        QuotaAccessState::Exhausted
    );
    assert!(store.has_quota(account_id));
}

#[tokio::test]
async fn successful_http_sse_rate_limit_event_persists_structured_exhaustion() {
    let store = Arc::new(MemoryAccountStore::default());
    let account_id = "acct_http_sse_exhausted";
    create_account(&store, account_id).await;
    let reset_at = 1_900_000_000_u64;
    let rate_limit_event = json!({
        "type": "codex.rate_limits",
        "credits": {"has_credits": true, "unlimited": false},
        "rate_limits": {
            "allowed": false,
            "limit_reached": true,
            "primary": {
                "used_percent": 42,
                "window_minutes": 300,
                "reset_at": reset_at,
            },
        },
    });
    let completed_event = json!({
        "type": "response.completed",
        "response": {
            "id": "resp_http_sse_exhausted",
            "model": "gpt-5.4",
            "status": "completed",
            "output": [],
            "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2},
        },
    });
    let body = format!(
        "event: codex.rate_limits\ndata: {rate_limit_event}\n\nevent: response.completed\ndata: {completed_event}\n\n"
    );
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_http_sse_exhausted", CancellationToken::new()),
        )
        .await
        .expect("prepare provider stream");
    let mut response_metadata = None;
    while let Some(event) = stream.next().await {
        let event = event.expect("successful upstream response");
        if let Some(metadata) = event
            .response_observation()
            .and_then(|o| o.provider_metadata())
        {
            response_metadata = Some(serde_json::from_str::<Value>(metadata.as_json()).unwrap());
        }
    }
    assert_eq!(response_metadata.unwrap()["quotaCreditsUsed"], true);

    let account = store
        .account(account_id)
        .expect("account after HTTP SSE response");
    assert_eq!(account.credential_state(), CredentialState::Ready);
    assert_eq!(account.quota().access(), QuotaAccessState::Exhausted);
    assert!(store.has_quota(account_id));
}

#[test]
fn endpoint_observation_should_read_models_without_requiring_a_catalog() {
    let store = Arc::new(MemoryAccountStore::default());
    let provider = provider(&store);
    let client_key = ClientApiKeyId::new("key_endpoint_model").expect("client key");
    for model in [
        json!("gpt-image-future"),
        json!("gpt-5.6-sol"),
        json!(null),
        json!(42),
        json!(""),
    ] {
        let body = serde_json::to_vec(&json!({"model":model,"future":9007199254740993_u64}))
            .expect("body");
        let payload = RawJsonPayload::new("openai", Bytes::from(body)).expect("payload");
        let operations = [
            Operation::GenerateImage(ImageRequest::from_raw_json(
                ImageRequestKind::Generation,
                payload.clone(),
            )),
            Operation::GenerateImage(ImageRequest::from_raw_json(
                ImageRequestKind::Edit,
                payload.clone(),
            )),
            Operation::Search(StandaloneSearchRequest::from_raw_json(payload)),
        ];
        for operation in operations {
            let observation = provider.request_observation(&operation, &client_key);
            assert_eq!(
                observation
                    .requested_model
                    .as_ref()
                    .map(PublicModelId::as_str),
                model.as_str().filter(|model| !model.is_empty()),
            );
        }
    }
}

#[tokio::test]
async fn reasoning_effort_observation_follows_configuration_updates_across_continuations() {
    fn completed(index: usize) -> Value {
        json!({"type":"response.completed","response":{
            "id":format!("resp_effort_{index}"),"model":"gpt-5.4","status":"completed",
            "output":[],"reasoning":{"effort":if index == 4 { "high" } else { "medium" }},
            "usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}
        }})
    }

    for use_websocket in [false, true] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_provider_contract").await;
        let http = MockServer::start().await;
        let count = std::sync::atomic::AtomicUsize::new(0);
        Mock::given(method("POST"))
            .and(path("/codex/responses"))
            .respond_with(move |_: &wiremock::Request| {
                let index = count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(format!("data: {}\n\n", completed(index)))
            })
            .mount(&http)
            .await;
        let (base_url, websocket_server) = if use_websocket {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut websocket = accept_codex_test_websocket(socket).await;
                let mut frames = Vec::new();
                for index in 0..5 {
                    let message = websocket.next().await.unwrap().unwrap();
                    let frame: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                    assert_eq!(frame["type"], "response.create");
                    frames.push(frame);
                    websocket
                        .send(Message::Text(completed(index).to_string().into()))
                        .await
                        .unwrap();
                }
                frames
            });
            (base_url, Some(server))
        } else {
            (http.uri(), None)
        };
        let provider = provider_with_base_url(&store, base_url);
        let client_key = ClientApiKeyId::new("key_openai_contract").unwrap();
        let mut session_state = Some(
            ProviderSessionState::new(
                "openai",
                json!({
                    "account_id":"acct_provider_contract",
                    "conversation_id":"effort-observation",
                    "continuation_scope":if use_websocket { "connection_local" } else { "persisted" },
                })
                .as_object()
                .unwrap()
                .clone(),
            )
            .unwrap(),
        );
        let mut originals = Vec::new();
        for (index, (baseline, update, expected)) in [
            ("medium", Some("high"), "high"),
            ("medium", None, "high"),
            ("medium", Some("low"), "low"),
            ("medium", None, "medium"),
            ("high", None, "high"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut input = Vec::new();
            if let Some(effort) = update {
                input.push(json!({"type":"configuration_update","reasoning":{"effort":effort}}));
            }
            input.push(json!({"type":"message","role":"user","content":"next turn"}));
            let mut body = json!({
                "model":"gpt-5.4","input":input,"reasoning":{"effort":baseline},
                "session_id":"effort-observation","store":!use_websocket,
            });
            let previous = (index > 0 && index != 3).then(|| format!("resp_effort_{}", index - 1));
            if let Some(previous) = &previous {
                body["previous_response_id"] = json!(previous);
            }
            let mut protocol_context =
                Map::from_iter([("use_websocket".to_owned(), json!(use_websocket))]);
            if use_websocket {
                protocol_context.insert(
                    "downstream_websocket_connection_id".to_owned(),
                    json!("ws_effort"),
                );
            }
            let mut generate = GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object("openai", body.as_object().unwrap().clone())
                    .unwrap()
                    .with_context(protocol_context),
            );
            if let Some(state) = session_state.take() {
                generate = generate.with_provider_session_state(state);
            }
            let operation = Operation::Generate(generate);
            let provider_observation = provider.request_observation(&operation, &client_key);
            let Operation::Generate(generate) = &operation else {
                panic!("generate operation");
            };
            let payload = generate.protocol_payload();
            let observation = gateway_protocol::request::request_observation(
                payload.protocol(),
                payload.body(),
                payload.context(),
                provider_observation
                    .previous_reasoning_effort_override
                    .as_deref(),
            );
            assert_eq!(observation.reasoning_effort.as_deref(), Some(expected));
            let binding = previous.as_ref().map(|previous| {
                ContinuationBinding::Pinned(NativeContinuationPin::new(
                    PreviousResponseId::new(previous),
                    PreviousResponseId::new(previous),
                    client_key.clone(),
                    ProviderKind::new("openai").unwrap(),
                    ProviderAccountId::new("acct_provider_contract").unwrap(),
                ))
            });
            let context = AttemptContext::new(
                RequestAttemptContext::new(
                    ModelRequestId::new(format!("req_effort_{index}")).unwrap(),
                    client_key.clone(),
                ),
                NonZeroU32::new(1).unwrap(),
                SystemTime::now() + Duration::from_secs(30),
                account_policy(),
                AccountAttemptContext::new(BTreeSet::new(), None, None)
                    .with_account_scope(contract_account_scope()),
                binding,
                CancellationToken::new(),
            )
            .with_continuation_attempt(if previous.is_some() {
                ContinuationAttempt::Native
            } else {
                ContinuationAttempt::None
            });
            let mut stream = Arc::clone(&provider)
                .execute(planned_request("openai", operation), context)
                .await
                .unwrap();
            while let Some(event) = timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
            {
                let event = event.unwrap_or_else(|error| {
                    panic!("use_websocket={use_websocket}, turn={index}: {error:?}")
                });
                if let Some(update) = event.session_update() {
                    session_state = Some(update.clone());
                }
            }
            assert!(session_state.is_some());
            originals.push(body);
        }
        let forwarded = if let Some(server) = websocket_server {
            timeout(Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap()
        } else {
            http.received_requests()
                .await
                .unwrap()
                .iter()
                .map(captured_request_body)
                .collect()
        };
        assert_eq!(forwarded.len(), originals.len());
        for (forwarded, original) in forwarded.iter().zip(&originals) {
            assert_eq!(forwarded["input"], original["input"]);
            assert_eq!(forwarded["reasoning"], original["reasoning"]);
            assert_eq!(
                forwarded.get("previous_response_id"),
                original.get("previous_response_id")
            );
        }
    }
}

#[test]
fn request_observation_only_inherits_native_openai_session_configuration() {
    let store = Arc::new(MemoryAccountStore::default());
    let provider = provider(&store);
    let client = ClientApiKeyId::new("key_session_observation").unwrap();
    for (owner, extension_owned, expected) in [
        ("openai", false, Some("high")),
        ("xai", false, None),
        ("openai", true, None),
    ] {
        let mut state = ProviderSessionState::new(
            owner,
            json!({
                "account_id":"acct_observation", "conversation_id":"session",
                "reasoning_effort_override":"high", "continuation_scope":"persisted"
            })
            .as_object()
            .unwrap()
            .clone(),
        )
        .unwrap();
        if extension_owned {
            state = state.with_extension_owner(gateway_core::operation::ExtensionSessionOwner {
                instance_id: "plugin".into(),
                contribution_id: "adapter".into(),
                adapter_id: "adapter".into(),
                generation: 1,
                incarnation: "incarnation".into(),
                connection_local: true,
            });
        }
        let operation = Operation::Generate(
            GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object(
                    "openai",
                    json!({"previous_response_id":"resp_previous"})
                        .as_object()
                        .unwrap()
                        .clone(),
                )
                .unwrap(),
            )
            .with_provider_session_state(state),
        );
        assert_eq!(
            provider
                .request_observation(&operation, &client)
                .previous_reasoning_effort_override
                .as_deref(),
            expected
        );
    }
}

#[tokio::test]
async fn provider_compiles_catalog_presentation_for_codex_models() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_presentation").await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_raw(OFFICIAL_FIXTURE.to_vec(), "application/json"),
        )
        .mount(&server)
        .await;
    let provider = provider_with_catalog_and_base_url(&store, server.uri()).await;

    let capabilities = provider
        .query_model_capabilities()
        .await
        .expect("capabilities");

    assert_eq!(capabilities.len(), 1);
    assert_eq!(capabilities[0].upstream_model().as_str(), "gpt-5.4");
    let presentation = capabilities[0]
        .presentation()
        .expect("Codex model presentation");
    assert_eq!(presentation.display_name(), Some("GPT-5.4"));
    assert_eq!(
        presentation.description(),
        Some("Frontier agentic coding model.")
    );
    assert_eq!(presentation.supported_reasoning_efforts(), ["low", "high"]);
    assert_eq!(presentation.default_reasoning_effort(), Some("low"));
    assert_eq!(presentation.context_window_tokens(), Some(272_000));
    assert_eq!(presentation.max_context_window_tokens(), Some(272_000));
    assert!(presentation.image_input());
    assert!(presentation.agent_tools());
    assert!(presentation.parallel_tool_calls());
    assert!(presentation.search_tool());
    assert!(presentation.image_detail_original());
    assert!(presentation.verbosity());
    assert!(!presentation.hidden());
    assert_eq!(
        presentation.service_tiers(),
        [ModelServiceTier::new(
            "priority",
            "Fast",
            "Priority processing."
        )]
    );

    let scope = FrozenAccountScope::new(
        Arc::new(RuntimeAccountDirectory::new(BTreeMap::from([(
            ProviderAccountId::new("acct_presentation").expect("account"),
            RuntimeAccount::new(
                ProviderKind::new("openai").expect("provider"),
                BTreeSet::new(),
            ),
        )]))),
        ClientRoutingScope::all_accounts(),
    );
    let native = provider
        .query_client_model_catalog(
            &ClientApiKeyId::new("key_catalog").unwrap(),
            &scope,
            "openai",
            "0.154.0",
            None,
            false,
        )
        .await
        .expect("native catalog")
        .expect("supported");
    let original: Value = serde_json::from_slice(OFFICIAL_FIXTURE).expect("fixture");
    let document: Value = serde_json::from_slice(match &native[0].content {
        gateway_core::routing::ProviderModelContent::Native(payload) => payload.body(),
        _ => panic!("expected native model"),
    })
    .expect("document");
    assert_eq!(document, original["models"][0]);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn provider_preserves_independent_catalog_context_windows() {
    for (context_window, max_context_window) in [
        (Some(272_000), Some(872_000)),
        (Some(272_000), None),
        (None, Some(872_000)),
        (None, None),
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_context_windows").await;
        let server = MockServer::start().await;
        let mut model = json!({"slug": "gpt-5.6-terra", "display_name": "GPT-5.6-Terra"});
        if let Some(context_window) = context_window {
            model["context_window"] = json!(context_window);
        }
        if let Some(max_context_window) = max_context_window {
            model["max_context_window"] = json!(max_context_window);
        }
        Mock::given(method("GET"))
            .and(path("/codex/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [model]})))
            .expect(1)
            .mount(&server)
            .await;
        let provider = provider_with_catalog_and_base_url(&store, server.uri()).await;

        let capabilities = provider
            .query_model_capabilities()
            .await
            .expect("catalog model capabilities");
        let presentation = capabilities[0].presentation().expect("model presentation");

        assert_eq!(
            (
                presentation.context_window_tokens(),
                presentation.max_context_window_tokens(),
            ),
            (context_window, max_context_window),
        );
    }
}

#[tokio::test]
async fn provider_routes_catalog_model_when_supported_in_api_is_false() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_non_api_model").await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/codex/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_raw(
                    br#"{"models":[{"slug":"gpt-5.6-sol-wm","display_name":"GPT-5.6-Sol-WM","supported_in_api":false,"visibility":"hide"}]}"#,
                    "application/json",
                ),
        )
        .mount(&server)
        .await;
    let provider = provider_with_catalog_and_base_url(&store, server.uri()).await;

    let capabilities = provider
        .query_model_capabilities()
        .await
        .expect("catalog model capabilities");
    let model = capabilities.first().expect("catalog model");

    assert!(
        model
            .capabilities()
            .match_requirements(&CapabilityRequirements::new(OperationKind::Generate))
            .is_some()
    );
}

#[tokio::test]
async fn completed_websocket_response_resets_consecutive_failure_budget() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_websocket_close").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let base_url = format!("http://{}", listener.local_addr().expect("address"));
    let server = tokio::spawn(async move {
        let mut active = None;
        for succeeds in [false, true, false, false, true] {
            if active.is_none() {
                let (stream, _) = listener.accept().await.expect("accept WS");
                active = Some(accept_codex_test_websocket(stream).await);
            }
            let ws = active.as_mut().expect("active connection");
            ws.next().await.expect("request").expect("valid frame");
            if succeeds {
                ws.send(Message::Text(json!({"type":"response.created","response":{"id":"resp_budget_reset","model":"gpt-5.4"}}).to_string().into())).await.expect("created response");
                ws.send(Message::Text(json!({"type":"response.completed","response":{"id":"resp_budget_reset","model":"gpt-5.4","status":"completed","output":[]}}).to_string().into())).await.expect("complete response");
            } else {
                ws.close(None).await.expect("close connection");
                active = None;
            }
        }
    });
    let provider = provider_with_base_url_and_retry_budget(&store, base_url, 2);
    for (index, succeeds) in [false, true, false, false, true].into_iter().enumerate() {
        let operation = Operation::Generate(generate_with_persisted_session_context(
            "acct_websocket_close",
            "conversation-budget-reset",
            "budget-reset",
            "turn",
        ));
        let mut stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", operation),
                context(
                    &format!("req_reset_budget_{index}"),
                    CancellationToken::new(),
                ),
            )
            .await
            .expect("prepare request");
        assert_eq!(
            stream.metadata().transport().as_str(),
            "websocket",
            "request {index}"
        );
        let mut failed = false;
        let mut completed = false;
        while let Some(event) = stream.next().await {
            if let Ok(event) = &event {
                completed |= event
                    .canonical_facts()
                    .iter()
                    .any(|fact| matches!(fact, GatewayEvent::Completed(_)));
            }
            if event.is_err() {
                failed = true;
                break;
            }
        }
        assert_eq!(failed, !succeeds);
        assert_eq!(completed, succeeds);
    }
    server.await.expect("server");
}

#[tokio::test]
async fn connection_limit_rejection_requests_one_provider_retry_and_reconnects_in_pool() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_websocket_close").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let base_url = format!("http://{}", listener.local_addr().expect("address"));
    let server = tokio::spawn(async move {
        for first in [true, false] {
            let (stream, _) = listener.accept().await.expect("accept WS");
            let mut ws = accept_codex_test_websocket(stream).await;
            ws.next().await.expect("request").expect("valid frame");
            // 真实上游先发送元数据，随后仍可能在空前导后拒绝连接寿命
            if first {
                for event in [
                    json!({"type":"codex.response.metadata","model":"gpt-5.4"}),
                    json!({"type":"response.created","response":{"id":"resp_expired","output":[]}}),
                    json!({"type":"response.in_progress","response":{"id":"resp_expired","output":[]}}),
                    json!({"type":"response.metadata","response_id":"resp_expired","headers":{"x-codex-turn-state":"turn-expired"}}),
                ] {
                    ws.send(Message::Text(event.to_string().into()))
                        .await
                        .expect("prelude");
                }
            }
            let event = if first {
                json!({"type":"error","status":400,"headers":{"x-request-id":"req-limit-retry"},"error":{"code":"websocket_connection_limit_reached","type":"invalid_request_error","message":"connection expired"}})
            } else {
                json!({"type":"response.completed","response":{"id":"resp_reconnected","model":"gpt-5.4","status":"completed","output":[]}})
            };
            if !first {
                ws.send(Message::Text(json!({"type":"response.created","response":{"id":"resp_reconnected","model":"gpt-5.4"}}).to_string().into())).await.expect("created response");
            }
            ws.send(Message::Text(event.to_string().into()))
                .await
                .expect("send response");
        }
    });
    let provider = provider_with_base_url_and_retry_budget(&store, base_url, 1);
    let operation = || {
        Operation::Generate(generate_with_persisted_session_context(
            "acct_websocket_close",
            "conversation-rejected",
            "rejected",
            "turn",
        ))
    };
    let mut stream = Arc::clone(&provider)
        .execute(
            planned_request("openai", operation()),
            context("req_rejected", CancellationToken::new()),
        )
        .await
        .expect("prepare request");
    let error = loop {
        match stream.next().await {
            Some(Ok(_)) => {}
            Some(Err(error)) => break error,
            None => panic!("expected rejection"),
        }
    };
    assert_eq!(error.send_state(), UpstreamSendState::Sent);
    assert!(error.replay_is_safe());
    assert!(
        matches!(error.pre_delivery_retry(), Some(PreDeliveryRetry::SameAccountTransportRetry { retry_index, .. }) if retry_index.get() == 1)
    );
    assert_eq!(error.upstream_status(), Some(400));
    assert_eq!(
        error.upstream_request_id().map(|id| id.as_str()),
        Some("req-limit-retry")
    );
    let visible = error
        .client_visible_upstream_error()
        .expect("original limit error");
    assert_eq!(visible.message(), "connection expired");
    assert_eq!(visible.error_type(), Some("invalid_request_error"));
    assert!(
        error
            .raw_upstream_error()
            .expect("original frame")
            .as_str()
            .contains("req-limit-retry")
    );
    drop(stream);
    let retry_context = context("req_rejected", CancellationToken::new()).with_transport(
        AttemptTransport::Retry(NonZeroU32::new(1).expect("retry index")),
    );
    let mut retry = provider
        .execute(planned_request("openai", operation()), retry_context)
        .await
        .expect("prepare retry");
    let mut pooled = false;
    while let Some(event) = retry.next().await {
        let event = event.expect("retry succeeds");
        pooled |= event.response_observation().is_some_and(|observation| {
            observation.websocket_pool() == Some(WebSocketPoolKind::New)
        });
    }
    assert!(pooled);
    server.await.expect("server");
}

#[tokio::test]
async fn error_body_read_failure_preserves_http_sse_response_facts_without_replay() {
    assert_error_body_read_failure(false).await;
}

#[tokio::test]
async fn error_body_read_failure_preserves_http_json_response_facts_without_replay() {
    assert_error_body_read_failure(true).await;
}

async fn assert_error_body_read_failure(image: bool) {
    for status in [401, 429, 503] {
        for chunked in [false, true] {
            let store = Arc::new(MemoryAccountStore::default());
            create_account(&store, "acct_provider_contract").await;
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
            let base_url = format!("http://{}", listener.local_addr().expect("address"));
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("accept HTTP");
                read_http_request(&mut stream).await;
                let framing = if chunked {
                    "transfer-encoding: chunked"
                } else {
                    "content-length: 4096"
                };
                stream
                    .write_all(format!(
                        "HTTP/1.1 {status} Error\r\n{framing}\r\ncontent-type: application/json\r\nx-request-id: req-body-truncated\r\nretry-after: 99\r\nconnection: close\r\n\r\n"
                    ).as_bytes())
                    .await
                    .expect("headers");
                if chunked {
                    stream.write_all(b"1000\r\n").await.expect("chunk size");
                }
                stream
                    .write_all(b"{\"error\":{\"message\":\"synthetic-private-body")
                    .await
                    .expect("partial body");
                stream.shutdown().await.expect("truncate response");
            });
            let provider = provider_with_base_url_and_retry_budget(&store, base_url, 0);
            let request = if image {
                let payload = RawJsonPayload::new(
                    "openai",
                    Bytes::from_static(br#"{"model":"gpt-image-2","prompt":"test"}"#),
                )
                .expect("image payload");
                planned_provider_endpoint_request(
                    "openai",
                    Operation::GenerateImage(ImageRequest::from_raw_json(
                        ImageRequestKind::Generation,
                        payload,
                    )),
                )
            } else {
                planned_request("openai", http_generate_operation())
            };
            let mut stream = provider
                .execute(
                    request,
                    context("req_body_read_failure", CancellationToken::new()),
                )
                .await
                .expect("prepare");
            let mut observation = None;
            let error = timeout(Duration::from_secs(5), async {
                loop {
                    match stream.next().await {
                        Some(Ok(event)) => {
                            if let Some(current) = event.response_observation() {
                                observation = Some(current.clone());
                            }
                        }
                        Some(Err(error)) => break error,
                        None => panic!("expected body read failure"),
                    }
                }
            })
            .await
            .expect("bounded body read");
            server.await.expect("server");
            assert_eq!(
                error.upstream_status(),
                Some(status),
                "image={image}, chunked={chunked}"
            );
            assert_eq!(
                error.upstream_request_id().map(|id| id.as_str()),
                Some("req-body-truncated")
            );
            assert_eq!(error.kind(), ProviderErrorKind::Transport);
            assert_eq!(error.send_state(), UpstreamSendState::Ambiguous);
            assert!(!error.replay_is_safe());
            assert!(error.pre_delivery_retry().is_none());
            assert!(error.retry_after().is_none());
            assert!(error.client_visible_upstream_response().is_none());
            assert!(error.raw_upstream_error().is_none());
            let diagnostic = error.diagnostic().expect("body read diagnostic");
            assert_eq!(diagnostic.stage(), Some("receive"));
            assert_eq!(diagnostic.code(), Some("body_read_failed"));
            assert!(!diagnostic.as_str().contains("synthetic-private"));
            let observation = observation.expect("known HTTP response facts");
            assert_eq!(observation.status_code(), Some(status));
            assert_eq!(
                observation.request_id().map(|id| id.as_str()),
                Some("req-body-truncated")
            );
        }
    }
}

#[tokio::test]
async fn websocket_failure_headers_override_opening_id_without_changing_raw_events() {
    for (headers, expected) in [
        (
            json!({"X-Request-Id": "req-current-error", "authorization": "synthetic-private-token"}),
            "req-current-error",
        ),
        (
            json!({"x-request-id": "", "x-oai-request-id": "é", "X-OpenAI-Request-ID": "req-openai", "x-ms-request-id": "req-ms"}),
            "req-openai",
        ),
        (
            json!({"x-openai-request-id": " ", "X-Ms-Request-Id": "req-ms"}),
            "req-ms",
        ),
        (json!({"x-ms-request-id": 123}), "123"),
    ] {
        assert_websocket_failure_headers(headers, Some(expected), false).await;
    }
}

#[tokio::test]
async fn websocket_failure_without_valid_headers_does_not_claim_opening_request_id() {
    for headers in [
        Value::Null,
        json!({}),
        json!({"x-request-id": " "}),
        json!({"x-request-id": ["invalid"], "x-oai-request-id": "\r\ninvalid"}),
        json!({"x-openai-request-id": {"invalid": true}, "x-ms-request-id": "é"}),
    ] {
        assert_websocket_failure_headers(headers, None, false).await;
    }
}

#[tokio::test]
async fn reused_websocket_response_failed_uses_current_request_id() {
    for name in ["X-Oai-Request-Id", "X-OpenAI-Request-ID", "X-Ms-Request-Id"] {
        assert_websocket_failure_headers(
            json!({"x-request-id": "", (name): "req-reused-error"}),
            Some("req-reused-error"),
            true,
        )
        .await;
    }
}

async fn assert_websocket_failure_headers(headers: Value, request_id: Option<&str>, reuse: bool) {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let base_url = format!("http://{}", listener.local_addr().expect("address"));
    let upstream_error = json!({
        "code":"invalid_request","type":"invalid_request_error","message":"synthetic failure"
    });
    let raw = if reuse {
        json!({
            "type":"response.failed", "status_code":400, "headers":headers,
            "response":{"id":"resp-failed","status":"failed","error":upstream_error}
        })
    } else {
        json!({"type":"error", "status":400, "headers":headers, "error":upstream_error})
    }
    .to_string();
    let server_raw = raw.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept WS");
        let mut ws = crate::transport::accept_codex_test_websocket_with(stream, |_, response| {
            response
                .headers_mut()
                .insert("x-request-id", "req-opening".parse().expect("ID"));
        })
        .await;
        if reuse {
            ws.next()
                .await
                .expect("first request")
                .expect("valid frame");
            ws.send(Message::Text(
                json!({
                    "type":"response.created","response":{"id":"resp-initial","model":"gpt-5.4"}
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("created");
            ws.send(Message::Text(json!({
                "type":"response.completed","response":{"id":"resp-initial","model":"gpt-5.4","status":"completed","output":[]}
            }).to_string().into())).await.expect("completed");
        }
        ws.next().await.expect("request").expect("valid frame");
        ws.send(Message::Text(
            json!({
                "type":"response.metadata","headers":{"x-request-id":"req-metadata"}
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("metadata");
        ws.send(Message::Text(server_raw.into()))
            .await
            .expect("error frame");
    });
    let provider = provider_with_base_url_and_retry_budget(&store, base_url, 0);
    let operation = || {
        Operation::Generate(generate_with_persisted_session_context(
            "acct_provider_contract",
            "conversation-error-headers",
            "session-error-headers",
            "thread",
        ))
    };
    if reuse {
        let mut first = Arc::clone(&provider)
            .execute(
                planned_request("openai", operation()),
                context("req_ws_initial", CancellationToken::new()),
            )
            .await
            .expect("prepare first request");
        timeout(Duration::from_secs(5), async {
            while let Some(event) = first.next().await {
                event.expect("successful first request");
            }
        })
        .await
        .expect("bounded first request");
    }
    let mut stream = provider
        .execute(
            planned_request("openai", operation()),
            context("req_ws_headers", CancellationToken::new()),
        )
        .await
        .expect("prepare");
    let mut delivered = Vec::new();
    let mut observation = None;
    let mut error = timeout(Duration::from_secs(5), async {
        loop {
            match stream.next().await {
                Some(Ok(event)) => {
                    if let Some(current) = event.response_observation() {
                        observation = Some(current.clone());
                    }
                    delivered.push(event);
                }
                Some(Err(error)) => break error,
                None => panic!("expected error"),
            }
        }
    })
    .await
    .expect("bounded failure");
    server.await.expect("server");
    assert_eq!(
        error.upstream_request_id().map(|id| id.as_str()),
        request_id
    );
    let observation = observation.expect("failure observation");
    assert_eq!(observation.status_code(), Some(400));
    let metadata: Value = serde_json::from_str(
        observation
            .provider_metadata()
            .expect("provider facts")
            .as_json(),
    )
    .expect("metadata JSON");
    assert_eq!(metadata["websocketOpeningRequestId"], "req-opening");
    assert_eq!(observation.request_id().map(|id| id.as_str()), request_id);
    if reuse {
        assert_eq!(observation.websocket_pool(), Some(WebSocketPoolKind::Reuse));
    }
    assert_eq!(error.upstream_status(), Some(400));
    assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
    assert_eq!(error.send_state(), UpstreamSendState::Sent);
    assert!(!error.replay_is_safe());
    assert_eq!(error.raw_upstream_error().expect("raw error").as_str(), raw);
    delivered.extend(error.take_atomic_client_events());
    let events = delivered;
    let event_type = if reuse { "response.failed" } else { "error" };
    assert_eq!(
        events
            .iter()
            .filter_map(|event| event.wire_event()?.event_type())
            .collect::<Vec<_>>(),
        vec!["response.metadata", event_type],
        "original metadata and failure are delivered in order",
    );
    let wire = events
        .iter()
        .filter_map(|event| event.wire_event())
        .find(|wire| wire.event_type() == Some(event_type))
        .and_then(|wire| wire.raw_websocket_message())
        .expect("raw frame");
    assert_eq!(wire, raw);
}

#[tokio::test]
async fn connection_limit_payload_survives_exhausted_retry_budget() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let base_url = format!("http://{}", listener.local_addr().expect("address"));
    let raw = r#"{ "type":"error", "status":400, "headers":{"x-request-id":"req-limit-final","retry-after":"600"}, "error":{"code":"websocket_connection_limit_reached","type":"invalid_request_error","message":"synthetic expired connection"}, "retry_after_seconds":99, "future":9007199254740993 }"#;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept WS");
        let mut ws = accept_codex_test_websocket(stream).await;
        ws.next().await.expect("request").expect("valid frame");
        ws.send(Message::Text(raw.into()))
            .await
            .expect("limit frame");
        assert!(
            timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "Provider reports recovery intent, never sends a hidden retry"
        );
    });
    let provider = provider_with_base_url_and_retry_budget(&store, base_url, 0);
    let operation =
        || Operation::Generate(generate_with_session_context("session-limit", None, None));
    let mut stream = Arc::clone(&provider)
        .execute(
            planned_request("openai", operation()),
            context("req_limit_final", CancellationToken::new()),
        )
        .await
        .expect("prepare");
    let mut observation = None;
    let error = timeout(Duration::from_secs(5), async {
        loop {
            match stream.next().await {
                Some(Ok(event)) => {
                    assert!(!event.has_client_event(), "lifetime preflight stays atomic");
                    if let Some(current) = event.response_observation() {
                        observation = Some(current.clone());
                    }
                }
                Some(Err(error)) => break error,
                None => panic!("expected limit rejection"),
            }
        }
    })
    .await
    .expect("bounded rejection");
    server.await.expect("server");
    assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
    assert_eq!(error.send_state(), UpstreamSendState::Sent);
    assert!(error.replay_is_safe());
    assert!(matches!(
        error.pre_delivery_retry(),
        Some(PreDeliveryRetry::SameAccountTransportFallback)
    ));
    assert!(
        error.retry_after().is_none(),
        "raw retry hint must not alter existing lifetime recovery policy"
    );
    assert_eq!(error.upstream_status(), Some(400));
    assert_eq!(
        error.upstream_request_id().map(|id| id.as_str()),
        Some("req-limit-final")
    );
    assert_eq!(error.raw_upstream_error().expect("raw frame").as_str(), raw);
    let visible = error
        .client_visible_upstream_error()
        .expect("original structured error");
    assert_eq!(visible.message(), "synthetic expired connection");
    assert_eq!(visible.error_type(), Some("invalid_request_error"));
    assert!(
        !error
            .diagnostic()
            .expect("safe diagnostic")
            .as_str()
            .contains("synthetic expired")
    );
    assert!(error.client_visible_upstream_response().is_none());
    let observation = observation.expect("failure observation");
    assert_eq!(observation.status_code(), Some(400));
    assert_eq!(
        observation.request_id().map(|id| id.as_str()),
        Some("req-limit-final")
    );
    drop(stream);
    tokio::time::pause();
    for expected in ["http_sse", "websocket"] {
        tokio::time::advance(Duration::from_mins(5)).await;
        let stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", operation()),
                context("req_limit_later", CancellationToken::new()),
            )
            .await
            .unwrap();
        assert_eq!(stream.metadata().transport().as_str(), expected);
    }
}

#[tokio::test]
async fn api_key_native_endpoints_preserve_bodies_headers_and_own_base_url() {
    for (prefix, discovered) in ["", "/v1", "/custom/v2"]
        .into_iter()
        .flat_map(|prefix| [false, true].map(|discovered| (prefix, discovered)))
    {
        let upstream = MockServer::start().await;
        let oauth = MockServer::start().await;
        let store = Arc::new(MemoryAccountStore::default());
        store.peer_discovered.store(discovered, Ordering::SeqCst);
        store
            .seed_api_key(
                "acct_provider_contract",
                format!("{}{prefix}", upstream.uri()),
                provider_openai::credential::ResponsesTransport::Http,
            )
            .await;
        let provider = provider_with_base_url(&store, oauth.uri());
        let body = br#"{ "model":"unlisted-model", "future":9007199254740993, "prompt":"first", "prompt":"last" }"#;
        let response = br#"{ "output":"opaque", "future":9007199254740993, "usage":{"input_tokens":3,"output_tokens":4,"total_tokens":7} }"#;
        for (index, endpoint) in ["/images/generations", "/images/edits", "/alpha/search"]
            .into_iter()
            .enumerate()
        {
            Mock::given(method("POST"))
                .and(path(format!("{prefix}{endpoint}")))
                .and(header("authorization", "Bearer sk-api-test-only"))
                .and(body_bytes(body.to_vec()))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("x-upstream-feature", "opaque")
                        .set_body_raw(response.to_vec(), "application/json"),
                )
                .expect(1)
                .mount(&upstream)
                .await;
            let payload = RawJsonPayload::new("openai", Bytes::copy_from_slice(body)).unwrap();
            let operation = match index {
                0 => Operation::GenerateImage(ImageRequest::from_raw_json(
                    ImageRequestKind::Generation,
                    payload,
                )),
                1 => Operation::GenerateImage(ImageRequest::from_raw_json(
                    ImageRequestKind::Edit,
                    payload,
                )),
                _ => Operation::Search(StandaloneSearchRequest::from_raw_json(payload)),
            };
            let mut stream = Arc::clone(&provider)
                .execute(
                    planned_provider_endpoint_request("openai", operation),
                    context_for_request(
                        RequestAttemptContext::new(
                            ModelRequestId::new(format!("req_api_endpoint_{index}")).unwrap(),
                            ClientApiKeyId::new("key_openai_contract").unwrap(),
                        )
                        .with_request_location(Some(global_request_location()))
                        .with_extension_scope(
                            gateway_core::engine::extensions::ExtensionCallScope::default()
                                .with_peer_route(
                                    "0123456789abcdef0123456789abcdef".parse().unwrap(),
                                ),
                        ),
                        CancellationToken::new(),
                    ),
                )
                .await
                .expect("API account eligible without a model catalog");
            let mut raw = None;
            let mut header_preserved = false;
            let mut usage = false;
            while let Some(event) = stream.next().await {
                let event = event.expect("raw endpoint response");
                if let Some(body) = event.wire_event().and_then(|wire| wire.raw_json_body()) {
                    raw = Some(body.clone());
                }
                if let Some(observation) = event.response_observation() {
                    header_preserved |= observation.client_headers().iter().any(|header| {
                        header.name() == "x-upstream-feature"
                            && header.value().as_ref() == b"opaque"
                    });
                }
                usage |= event
                    .canonical_facts()
                    .iter()
                    .any(|fact| matches!(fact, GatewayEvent::Usage(_)));
            }
            assert_eq!(raw.as_deref(), Some(response.as_slice()));
            assert!(header_preserved);
            if index < 2 {
                assert!(usage, "image usage uses the shared accounting path");
            }
        }
        assert!(oauth.received_requests().await.unwrap().is_empty());
        for request in upstream.received_requests().await.unwrap() {
            assert_eq!(
                request
                    .headers
                    .get(gateway_protocol::peer::ROUTE_HEADER)
                    .map(|value| value.to_str().unwrap()),
                discovered.then_some("0123456789abcdef0123456789abcdef")
            );
            for name in ["cookie", "chatgpt-account-id"] {
                assert!(!request.headers.contains_key(name));
            }
            assert_eq!(request.headers["originator"], "codex_cli_rs");
            assert_eq!(request.headers["version"], "0.144.0");
            assert_eq!(
                request.headers["user-agent"],
                wire_profile().snapshot().user_agent()
            );
        }
        upstream.verify().await;
    }
}

#[tokio::test]
async fn api_key_responses_forward_lite_memgen_and_native_compaction_with_catalog_eligibility() {
    let upstream = MockServer::start().await;
    let store = Arc::new(MemoryAccountStore::default());
    store
        .seed_api_key(
            "acct_provider_contract",
            upstream.uri(),
            provider_openai::credential::ResponsesTransport::Http,
        )
        .await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":"gpt-5.4"}]})))
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("x-openai-internal-codex-responses-lite", "true"))
        .and(header("x-openai-memgen-request", "true"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(CAPTURE_COMPLETED_SSE, "text/event-stream"),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    let provider =
        provider_with_catalog_and_base_url(&store, OFFICIAL_CODEX_BASE_URL.to_owned()).await;
    provider.query_model_capabilities().await.unwrap();
    let body = json!({"model":"gpt-5.4","input":[{"type":"compaction_trigger"}],"reasoning":{"effort":"future-effort"},"tools":[{"type":"future-tool"}],"future_option":{"nested":true}});
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", body.as_object().unwrap().clone())
            .unwrap()
            .with_context(Map::from_iter([
                ("responses_lite".to_owned(), json!("true")),
                ("memgen_request".to_owned(), json!("true")),
            ])),
    ));
    let mut stream = provider
        .execute(
            planned_request("openai", operation),
            context("req_api_native_features", CancellationToken::new()),
        )
        .await
        .expect("upstream judges capabilities");
    while let Some(event) = stream.next().await {
        event.expect("response");
    }
    let requests = upstream.received_requests().await.unwrap();
    let request = requests
        .iter()
        .find(|request| request.method == "POST")
        .unwrap();
    let captured: Value = serde_json::from_slice(&request.body).unwrap();
    for field in ["input", "reasoning", "tools", "future_option"] {
        assert_eq!(captured[field], body[field]);
    }
    upstream.verify().await;
}

const API_KEY_DOWNSTREAM_HEADERS: &[&str] = &[
    "cf-future-proxy-field",
    "x-forwarded-for",
    "x-stainless-runtime",
    "origin",
    "referer",
    "sec-ch-ua",
    "sec-fetch-site",
    "session_id",
    "x-openai-actor-authorization",
    "authorization",
    "cookie",
    "chatgpt-account-id",
];

const API_KEY_BUSINESS_HEADERS: &[&str] = &[
    "x-grok-turn-idx",
    "x-xai-future-field",
    "session-id",
    "thread-id",
    "x-codex-future",
    "x-openai-internal-future",
];

fn generate_with_downstream_headers() -> Operation {
    let mut headers: Vec<_> = API_KEY_DOWNSTREAM_HEADERS
        .iter()
        .chain(API_KEY_BUSINESS_HEADERS)
        .map(|name| json!([name, STANDARD.encode(b"downstream-value")]))
        .collect();
    headers.push(json!(["x-business-extension", STANDARD.encode(b"keep")]));
    for name in ["user-agent", "originator", "version"] {
        headers.push(json!([name, STANDARD.encode(b"downstream-profile")]));
    }
    Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            json!({"model": "gpt-5.4", "input": "hello"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap()
        .with_context(Map::from_iter([(
            "opaque_request_headers".to_owned(),
            json!(headers),
        )])),
    ))
}

#[tokio::test]
async fn api_key_default_http_uses_own_prefix_plain_json_and_only_own_authentication() {
    for (prefix, key, fedramp, discovered) in [
        ("", "sk-api-test-only", false),
        ("/v1", "sk-api-test-only", false),
        ("/custom/v2", "sk-api-test-only", false),
        ("/v1", "sk-proj-fedramp-test", true),
        ("/custom/v2", "sk-svcacct-fedramp-test", true),
        ("/v1", "sk-proj-FedRAMP-test", false),
        ("/v1", "sk-proj-fedrampish-test", false),
    ]
    .into_iter()
    .flat_map(|(prefix, key, fedramp)| {
        [false, true].map(move |discovered| (prefix, key, fedramp, discovered))
    }) {
        let upstream = MockServer::start().await;
        let oauth = MockServer::start().await;
        let store = Arc::new(MemoryAccountStore::default());
        store.peer_discovered.store(discovered, Ordering::SeqCst);
        store
            .seed_api_key_with_secret(
                "acct_provider_contract",
                format!("{}{prefix}", upstream.uri()),
                provider_openai::credential::ResponsesTransport::Http,
                provider_openai::credential::ApiKeyProtocol::Responses,
                key,
            )
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{prefix}/models")))
            .and(header("authorization", format!("Bearer {key}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data":[{"id":"gpt-5.4"}]})),
            )
            .expect(1)
            .mount(&upstream)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("{prefix}/responses")))
            .and(header("authorization", format!("Bearer {key}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(CAPTURE_COMPLETED_SSE, "text/event-stream"),
            )
            .expect(1)
            .mount(&upstream)
            .await;
        let (provider, quota) = provider_and_quota_with_catalog(
            &store,
            Arc::new(MemorySessionAffinity::default()),
            oauth.uri(),
            Arc::new(TestLeaseCoordinator::default()),
            DEFAULT_STREAM_MAX_RETRIES as u32,
        )
        .await;
        provider
            .query_model_capabilities()
            .await
            .expect("standard API catalog");
        let catalog = provider
            .query_client_model_catalog(
                &ClientApiKeyId::new("key_catalog").unwrap(),
                &contract_account_scope(),
                "openai",
                "1.0.0",
                None,
                false,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(catalog.len(), 1);
        assert!(matches!(
            catalog[0].content,
            gateway_core::routing::ProviderModelContent::Adapted(_)
        ));
        let mut stream = provider
            .execute(
                planned_request("openai", generate_with_downstream_headers()),
                context_for_request(
                    request_with_peer_route("req_api_http"),
                    CancellationToken::new(),
                ),
            )
            .await
            .expect("scheduled API account");
        while let Some(event) = stream.next().await {
            event.expect("completed API response");
        }
        quota.synchronize().await.expect("skip API account quota");
        assert!(oauth.received_requests().await.unwrap().is_empty());
        let requests = upstream.received_requests().await.unwrap();
        for request in &requests {
            let values = request
                .headers
                .get_all("x-openai-fedramp")
                .iter()
                .collect::<Vec<_>>();
            assert_eq!(values.len(), usize::from(fedramp));
            if fedramp {
                assert_eq!(values[0], "true");
            }
        }
        let request = requests
            .iter()
            .find(|request| request.method == "POST")
            .unwrap();
        assert!(!request.headers.contains_key("content-encoding"));
        assert_eq!(
            request
                .headers
                .get(gateway_protocol::peer::ROUTE_HEADER)
                .map(|value| value.to_str().unwrap()),
            discovered.then_some("0123456789abcdef0123456789abcdef")
        );
        for name in API_KEY_DOWNSTREAM_HEADERS
            .iter()
            .filter(|name| **name != "authorization")
        {
            assert!(!request.headers.contains_key(*name), "leaked {name}");
        }
        assert_eq!(request.headers["x-business-extension"], "keep");
        for name in API_KEY_BUSINESS_HEADERS {
            if matches!(*name, "session-id" | "thread-id") {
                assert_scoped_id(request.headers[*name].to_str().unwrap(), "downstream-value");
            } else {
                assert_eq!(request.headers[*name], "downstream-value", "lost {name}");
            }
        }
        for header in ["cookie", "chatgpt-account-id"] {
            assert!(!request.headers.contains_key(header), "unexpected {header}");
        }
        assert_eq!(request.headers["originator"], "codex_cli_rs");
        assert_eq!(request.headers["version"], "0.144.0");
        assert_eq!(
            request.headers["user-agent"],
            wire_profile().snapshot().user_agent()
        );
        let model_requests = requests
            .iter()
            .filter(|request| request.method == "GET")
            .collect::<Vec<_>>();
        assert_eq!(model_requests.len(), 1);
        {
            let model_request = model_requests[0];
            assert_eq!(model_request.url.query(), Some("client_version=0.144.0"));
            assert_eq!(
                model_request.headers["authorization"],
                format!("Bearer {key}")
            );
            assert_eq!(
                model_request.headers["user-agent"],
                wire_profile().snapshot().user_agent()
            );
            assert_eq!(model_request.headers["originator"], "codex_cli_rs");
            assert_eq!(model_request.headers["version"], "0.144.0");
            for header in ["cookie", "chatgpt-account-id"] {
                assert!(
                    !model_request.headers.contains_key(header),
                    "unexpected catalog {header}"
                );
            }
        }
        let body: Value = serde_json::from_slice(&request.body).expect("ordinary JSON");
        assert_eq!(body["stream"], true);
        assert_eq!(body["model"], "gpt-5.4");
        upstream.verify().await;
    }
}

#[tokio::test]
async fn disabled_api_key_diagnostic_preserves_authentication_and_transport_constraints() {
    let upstream = MockServer::start().await;
    let oauth = MockServer::start().await;
    let store = Arc::new(MemoryAccountStore::default());
    let account_id = "acct_provider_contract";
    store
        .seed_api_key(
            account_id,
            upstream.uri(),
            provider_openai::credential::ResponsesTransport::Http,
        )
        .await;
    let account = store.account(account_id).expect("API account");
    store
        .set_enabled(account.id(), false)
        .await
        .expect("disable API account");
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer sk-api-test-only"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                format!(
                    "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_scope_capture\",\"model\":\"gpt-5.4\"}}}}\n\n{CAPTURE_COMPLETED_SSE}"
                ),
                "text/event-stream",
            ),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    let provider = provider_with_base_url(&store, oauth.uri());
    let mut stream = Arc::clone(&provider)
        .execute(
            planned_request("openai", generate_operation()),
            diagnostic_context("req_disabled_api_http", account_id),
        )
        .await
        .expect("disabled API account diagnostic");
    let mut completed = false;
    while let Some(event) = stream.next().await {
        completed |= event
            .expect("API response")
            .canonical_facts()
            .iter()
            .any(|event| matches!(event, GatewayEvent::Completed(_)));
    }
    assert!(completed);

    let warmup = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            json!({"model":"gpt-5.4","input":[],"store":false,"generate":false})
                .as_object()
                .expect("warmup object")
                .clone(),
        )
        .expect("warmup payload"),
    ));
    let search = Operation::Search(StandaloneSearchRequest::from_raw_json(
        RawJsonPayload::new(
            "openai",
            Bytes::from_static(br#"{"id":"disabled-api-search","commands":{}}"#),
        )
        .expect("search payload"),
    ));
    let result = Arc::clone(&provider)
        .execute(
            planned_request("openai", warmup),
            diagnostic_context("req_disabled_api_restricted", account_id),
        )
        .await;
    let Err(error) = result else {
        panic!("diagnostic must preserve authentication and transport restrictions")
    };
    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    Mock::given(method("POST"))
        .and(path("/alpha/search"))
        .and(header("authorization", "Bearer sk-api-test-only"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"output":"ok"})))
        .expect(1)
        .mount(&upstream)
        .await;
    let mut stream = provider
        .execute(
            planned_provider_endpoint_request("openai", search),
            diagnostic_context("req_disabled_api_search", account_id),
        )
        .await
        .expect("Search uses the same diagnostic account");
    while let Some(event) = stream.next().await {
        event.expect("Search response");
    }
    assert!(oauth.received_requests().await.unwrap().is_empty());
    assert_eq!(upstream.received_requests().await.unwrap().len(), 2);
    assert!(!store.account(account_id).expect("API account").enabled());
}

#[tokio::test]
async fn api_key_http_account_is_rejected_before_websocket_warmup_or_old_revision_continuation() {
    let upstream = MockServer::start().await;
    let store = Arc::new(MemoryAccountStore::default());
    store
        .seed_api_key(
            "acct_provider_contract",
            upstream.uri(),
            provider_openai::credential::ResponsesTransport::Http,
        )
        .await;
    let provider = provider(&store);
    let warmup = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            json!({"model":"gpt-5.4","input":[],"store":false,"generate":false})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap(),
    ));
    assert!(
        Arc::clone(&provider)
            .execute(
                planned_request("openai", warmup),
                diagnostic_context("req_api_warmup", "acct_provider_contract")
            )
            .await
            .is_err()
    );
    let Operation::Generate(generate) = generate_operation() else {
        panic!("generate")
    };
    let stale = generate.with_provider_session_state(ProviderSessionState::new("openai", json!({"account_id":"acct_provider_contract","conversation_id":"old","credential_revision":9,"continuation_scope":"persisted"}).as_object().unwrap().clone()).unwrap());
    assert!(
        provider
            .execute(
                planned_request("openai", Operation::Generate(stale)),
                diagnostic_context("req_api_stale", "acct_provider_contract")
            )
            .await
            .is_err()
    );
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn api_key_websocket_uses_api_path_and_bearer_without_oauth_identity() {
    for (discovered, key, fedramp) in [
        (false, "sk-api-test-only", false),
        (true, "sk-api-test-only", false),
        (false, "sk-svcacct-fedramp-test", true),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/custom/v2", listener.local_addr().unwrap());
        let store = Arc::new(MemoryAccountStore::default());
        store.peer_discovered.store(discovered, Ordering::SeqCst);
        store
            .seed_api_key_with_secret(
                "acct_provider_contract",
                base,
                provider_openai::credential::ResponsesTransport::PreferWebsocket,
                provider_openai::credential::ApiKeyProtocol::Responses,
                key,
            )
            .await;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket =
                crate::transport::accept_codex_test_websocket_with(stream, |request, _| {
                    assert_eq!(request.uri().path(), "/custom/v2/responses");
                    assert_eq!(request.headers()["authorization"], format!("Bearer {key}"));
                    assert_eq!(
                        request
                            .headers()
                            .get("x-openai-fedramp")
                            .map(|h| h.to_str().unwrap()),
                        fedramp.then_some("true")
                    );
                    assert!(!request.headers().contains_key("chatgpt-account-id"));
                    assert!(!request.headers().contains_key("cookie"));
                    assert_eq!(
                        request
                            .headers()
                            .get(gateway_protocol::peer::ROUTE_HEADER)
                            .map(|value| value.to_str().unwrap()),
                        discovered.then_some("0123456789abcdef0123456789abcdef")
                    );
                    assert_eq!(request.headers()["originator"], "codex_cli_rs");
                    assert_eq!(request.headers()["version"], "0.144.0");
                    assert_eq!(
                        request.headers()["user-agent"],
                        wire_profile().snapshot().user_agent()
                    );
                    for name in API_KEY_DOWNSTREAM_HEADERS
                        .iter()
                        .filter(|name| **name != "authorization")
                    {
                        assert!(!request.headers().contains_key(*name), "leaked {name}");
                    }
                    assert_eq!(request.headers()["x-business-extension"], "keep");
                    for name in API_KEY_BUSINESS_HEADERS {
                        if matches!(*name, "session-id" | "thread-id") {
                            assert_scoped_id(
                                request.headers()[*name].to_str().unwrap(),
                                "downstream-value",
                            );
                        } else {
                            assert_eq!(request.headers()[*name], "downstream-value", "lost {name}");
                        }
                    }
                })
                .await;
            let frame = websocket.next().await.unwrap().unwrap();
            let payload: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            assert_eq!(payload["type"], "response.create");
            websocket.send(Message::Text(json!({"type":"response.completed","response":{"id":"resp_api_ws","model":"gpt-5.4","status":"completed","output":[],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}).to_string().into())).await.unwrap();
        });
        let provider = provider(&store);
        let mut stream = provider
            .execute(
                planned_request("openai", generate_with_downstream_headers()),
                diagnostic_context("req_api_ws", "acct_provider_contract"),
            )
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.expect("API WebSocket completion");
        }
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn api_key_websocket_search_activation_reuses_original_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let store = Arc::new(MemoryAccountStore::default());
    store
        .seed_api_key(
            "acct_provider_contract",
            base,
            provider_openai::credential::ResponsesTransport::PreferWebsocket,
        )
        .await;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut websocket = crate::transport::accept_codex_test_websocket(stream).await;
        for search in [false, true] {
            let frame = websocket.next().await.unwrap().unwrap();
            let payload: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            assert_eq!(
                payload["tools"].as_array().unwrap().len(),
                usize::from(search)
            );
            websocket
                .send(Message::Text(
                    crate::transport::completed_websocket_response("resp_api_search", 1, 1).into(),
                ))
                .await
                .unwrap();
        }
    });
    let provider = provider(&store);
    let session_state = ProviderSessionState::new(
        "openai",
        Map::from_iter([
            ("account_id".into(), json!("acct_provider_contract")),
            ("conversation_id".into(), json!("api-search-session")),
            ("continuation_scope".into(), json!("connection_local")),
        ]),
    )
    .unwrap();
    for tools in [json!([]), json!([{"type":"web_search"}])] {
        let operation = Operation::Generate(
            GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object(
                    "openai",
                    json!({
                        "model":"gpt-5.4", "input":"hello", "store":false,
                        "session_id":"api-search-session", "tools":tools
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                )
                .unwrap()
                .with_context(Map::from_iter([
                    ("use_websocket".into(), json!(true)),
                    (
                        "downstream_websocket_connection_id".into(),
                        json!("api-search-lane"),
                    ),
                ])),
            )
            .with_provider_session_state(session_state.clone()),
        );
        timeout(Duration::from_secs(3), async {
            let mut stream = Arc::clone(&provider)
                .execute(
                    planned_request("openai", operation),
                    diagnostic_context("req_api_search", "acct_provider_contract"),
                )
                .await
                .unwrap();
            while let Some(event) = stream.next().await {
                event.expect("API Key search activation should keep the same socket");
            }
        })
        .await
        .unwrap();
    }
    server.await.unwrap();
}

fn quota_continuation_operation(use_websocket: bool) -> Operation {
    Operation::Generate(
        GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(
                "openai",
                json!({
                    "model": "gpt-5.4", "input": [{"role":"user","content":"continue"}],
                    "previous_response_id": "resp_previous",
                    "session_id": "quota-replay", "thread_id": "quota-replay",
                })
                .as_object()
                .unwrap()
                .clone(),
            )
            .unwrap()
            .with_context(Map::from_iter([(
                "use_websocket".to_owned(),
                json!(use_websocket),
            )])),
        )
        .with_provider_session_state(
            generate_with_persisted_session_context(
                "acct_provider_contract",
                "conversation-quota",
                "quota-replay",
                "turn",
            )
            .provider_session_state("openai")
            .unwrap()
            .clone(),
        ),
    )
}

#[tokio::test]
async fn quota_continuation_opening_rejection_projects_replay_without_losing_upstream_facts() {
    for use_websocket in [false, true] {
        for (status, code, projects_replay, id_header) in [
            (429, "usage_limit_reached", true, "x-ms-request-id"),
            (429, "project_spend_limit_exceeded", false, "x-request-id"),
            (402, "insufficient_quota", true, "x-openai-request-id"),
            (429, "quota_exceeded", false, "x-request-id"),
            (429, "rate_limit_exceeded", false, "x-request-id"),
            (429, "slow_down", false, "x-request-id"),
            (429, "unknown_error", false, "x-request-id"),
        ] {
            let store = Arc::new(MemoryAccountStore::default());
            create_account(&store, "acct_provider_contract").await;
            let server = MockServer::start().await;
            let original =
                json!({"error": {"type": code, "code": code, "message": "upstream rejection"}});
            Mock::given(method(if use_websocket { "GET" } else { "POST" }))
                .and(path("/codex/responses"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("retry-after", "129600")
                        .insert_header("retry-after-ms", "129600123")
                        .insert_header(id_header, "req-upstream-quota")
                        .set_body_json(&original),
                )
                .expect(1)
                .mount(&server)
                .await;
            let mut stream = provider_with_base_url_and_retry_budget(&store, server.uri(), 0)
                .execute(
                    planned_request("openai", quota_continuation_operation(use_websocket)),
                    context("req_quota_replay", CancellationToken::new())
                        .with_continuation_attempt(ContinuationAttempt::Native),
                )
                .await
                .expect("prepare continuation");
            let mut error = loop {
                match stream.next().await {
                    Some(Ok(event)) => assert!(!event.has_client_event()),
                    Some(Err(error)) => break error,
                    None => panic!("expected rejection"),
                }
            };
            assert_eq!(error.upstream_status(), Some(status));
            assert_eq!(error.retry_after(), Some(Duration::from_secs(129_600)));
            assert_eq!(
                serde_json::from_str::<Value>(error.raw_upstream_error().unwrap().as_str())
                    .unwrap(),
                original
            );
            assert!(error.take_atomic_client_events().is_empty());
            let response = error.client_visible_upstream_response().unwrap();
            let client: Value = serde_json::from_slice(response.body()).unwrap();
            for (name, expected) in [("retry-after", "129600"), ("retry-after-ms", "129600123")] {
                let values: Vec<_> = response
                    .headers()
                    .iter()
                    .filter(|header| header.name().eq_ignore_ascii_case(name))
                    .map(|header| header.value().as_ref())
                    .collect();
                assert_eq!(values, [expected.as_bytes()]);
            }
            if projects_replay {
                assert_eq!(error.upstream_code().map(|code| code.as_str()), Some(code));
                assert_eq!(error.kind(), ProviderErrorKind::QuotaExhausted);
                assert_eq!(
                    error.continuation_recovery_disposition(),
                    Some(ContinuationRecoveryDisposition::ClientReplayRequired)
                );
                assert_eq!(response.status(), 400);
                assert_eq!(client["error"]["code"], "previous_response_not_found");
                assert!(
                    response
                        .headers()
                        .iter()
                        .any(|header| header.name() == id_header
                            && header.value().as_ref() == b"req-upstream-quota")
                );
                assert_eq!(
                    error.upstream_request_id().unwrap().as_str(),
                    "req-upstream-quota"
                );
                assert!(
                    !response
                        .headers()
                        .iter()
                        .any(|header| header.name() == "x-request-id")
                );
                assert_eq!(
                    store
                        .account("acct_provider_contract")
                        .unwrap()
                        .quota()
                        .access(),
                    QuotaAccessState::Exhausted
                );
            } else {
                assert_eq!(
                    error.continuation_recovery_disposition(),
                    (code == "slow_down")
                        .then_some(ContinuationRecoveryDisposition::ClientReplayRequired)
                );
                assert_eq!(response.status(), 429);
                assert_eq!(client, original);
            }
        }
    }
}

#[tokio::test]
async fn quota_continuation_stream_rejection_only_projects_before_delivery() {
    let reset_at = 1_900_000_000;
    for use_websocket in [false, true] {
        for semantic_output in [false, true] {
            for native_continuation in [false, true] {
                let store = Arc::new(MemoryAccountStore::default());
                create_account(&store, "acct_provider_contract").await;
                let mut events = vec![
                    json!({"type":"response.created","response":{"id":"resp_quota","model":"gpt-5.4"}}),
                ];
                if semantic_output {
                    events.push(json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"hello"}));
                }
                let original = json!({"type":"response.failed","response":{"id":"resp_quota","error":{
                    "code":"usage_limit_reached", "message":"You have reached your usage limit.",
                    "resets_at": reset_at, "limit_window_minutes": 300,
                    "headers": {"Retry-After-Ms":"9123"}
                }}});
                events.push(original.clone());
                let (base_url, _http_server, websocket_server) = if use_websocket {
                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let base_url = format!("http://{}", listener.local_addr().unwrap());
                    let server = tokio::spawn(async move {
                        let (socket, _) = listener.accept().await.unwrap();
                        let mut ws = accept_codex_test_websocket(socket).await;
                        ws.next().await.unwrap().unwrap();
                        for event in events {
                            ws.send(Message::Text(event.to_string().into()))
                                .await
                                .unwrap();
                        }
                    });
                    (base_url, None, Some(server))
                } else {
                    let server = MockServer::start().await;
                    let frames = events
                        .iter()
                        .map(|event| {
                            format!(
                                "event: {}\ndata: {event}\n\n",
                                event["type"].as_str().unwrap()
                            )
                        })
                        .collect::<String>();
                    Mock::given(method("POST"))
                        .and(path("/codex/responses"))
                        .respond_with(
                            ResponseTemplate::new(200)
                                .insert_header("x-request-id", "req-quota-stream")
                                .set_body_raw(frames, "text/event-stream"),
                        )
                        .expect(1)
                        .mount(&server)
                        .await;
                    (server.uri(), Some(server), None)
                };
                let operation = if native_continuation {
                    quota_continuation_operation(use_websocket)
                } else if use_websocket {
                    generate_operation()
                } else {
                    http_generate_operation()
                };
                let attempt = context("req_quota_stream", CancellationToken::new())
                    .with_continuation_attempt(if native_continuation {
                        ContinuationAttempt::Native
                    } else {
                        ContinuationAttempt::None
                    });
                let mut stream = provider_with_base_url(&store, base_url)
                    .execute(planned_request("openai", operation), attempt)
                    .await
                    .unwrap();
                let mut client_events = Vec::new();
                let mut error = loop {
                    match stream.next().await {
                        Some(Ok(event)) => {
                            if event.has_client_event() {
                                client_events.push(event);
                            }
                        }
                        Some(Err(error)) => break error,
                        None => panic!("expected quota failure"),
                    }
                };
                assert_eq!(error.kind(), ProviderErrorKind::QuotaExhausted);
                let quota = store.account("acct_provider_contract").unwrap().quota();
                assert_eq!(
                    quota.reset_at(),
                    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(reset_at))
                );
                assert_eq!(quota.limit_window_minutes(), Some(300));
                assert_eq!(error.send_state(), UpstreamSendState::Sent);
                assert_eq!(error.replay_is_safe(), !semantic_output);
                assert_eq!(
                    serde_json::from_str::<Value>(error.raw_upstream_error().unwrap().as_str())
                        .unwrap(),
                    original
                );
                client_events.extend(error.take_atomic_client_events());
                if native_continuation && !semantic_output {
                    assert!(
                        client_events
                            .iter()
                            .all(|event| event.is_replayable_prelude()),
                        "raw quota error must not override replay projection"
                    );
                    assert_eq!(
                        error.continuation_recovery_disposition(),
                        Some(ContinuationRecoveryDisposition::ClientReplayRequired)
                    );
                    assert_eq!(
                        error.client_visible_upstream_error().unwrap().code(),
                        Some("previous_response_not_found")
                    );
                    let headers = error.client_visible_upstream_response().unwrap().headers();
                    assert!(
                        headers
                            .iter()
                            .any(|h| h.name().eq_ignore_ascii_case("retry-after-ms")
                                && h.value().as_ref() == b"9123")
                    );
                    assert!(
                        !headers
                            .iter()
                            .any(|h| h.name().eq_ignore_ascii_case("retry-after"))
                    );
                    if !use_websocket {
                        assert_eq!(
                            error.upstream_request_id().unwrap().as_str(),
                            "req-quota-stream"
                        );
                        assert!(
                            error
                                .client_visible_upstream_response()
                                .unwrap()
                                .headers()
                                .iter()
                                .any(|header| header.name() == "x-request-id"
                                    && header.value().as_ref() == b"req-quota-stream")
                        );
                    }
                } else {
                    assert_ne!(
                        error.continuation_recovery_disposition(),
                        Some(ContinuationRecoveryDisposition::ClientReplayRequired)
                    );
                    assert_eq!(
                        client_events.last().unwrap().wire_event().unwrap().data(),
                        &original
                    );
                }
                if let Some(server) = websocket_server {
                    server.await.unwrap();
                }
            }
        }
    }
}

#[tokio::test]
async fn late_quota_continuation_rejection_requires_client_replay_before_output() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let original = json!({"type":"response.failed","response":{"id":"resp_quota","error":{"code":"usage_limit_reached","message":"limit reached"}}});
    let (base_url, release, _, server) = paused_chunked_sse_server(
        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_quota\",\"model\":\"gpt-5.4\"}}\n\n".to_owned(),
        format!("event: response.failed\ndata: {original}\n\n"),
    ).await;
    let mut stream = provider_with_base_url(&store, base_url)
        .execute(
            planned_request("openai", quota_continuation_operation(false)),
            context("req_quota_commit", CancellationToken::new())
                .with_continuation_attempt(ContinuationAttempt::Native),
        )
        .await
        .unwrap();
    let created = timeout(
        Duration::from_secs(1),
        precommit::next_client_event(&mut stream),
    )
    .await
    .unwrap();
    assert_eq!(
        created.wire_event().unwrap().event_type(),
        Some("response.created")
    );
    assert!(created.is_replayable_prelude());
    release.send(()).unwrap();
    let mut delivered_failure = false;
    let error = loop {
        match stream.next().await {
            Some(Ok(event)) => {
                delivered_failure |= event
                    .wire_event()
                    .is_some_and(|wire| wire.data() == &original);
            }
            Some(Err(error)) => break error,
            None => panic!("expected failure"),
        }
    };
    assert!(!delivered_failure);
    assert!(error.replay_is_safe());
    assert_eq!(
        error.continuation_recovery_disposition(),
        Some(ContinuationRecoveryDisposition::ClientReplayRequired)
    );
    server.await.unwrap();
}

#[tokio::test]
async fn native_queue_recovery_checks_an_immediate_spare_in_each_affinity_mode() {
    use gateway_core::account::AccountAffinity::{Preferred, Strict};
    use gateway_core::concurrency::ConcurrencyQueuePolicy;
    for mode in [Strict, Preferred] {
        let store = Arc::new(MemoryAccountStore::default());
        let owner = ProviderAccountId::new("acct_provider_contract").unwrap();
        create_account(&store, owner.as_str()).await;
        create_account(&store, "acct_affinity_switch_b").await;
        let leases = Arc::new(TestLeaseCoordinator::default());
        leases.busy_accounts.lock().unwrap().insert(owner.clone());
        let server = MockServer::start().await;
        let (provider, _) = provider_and_quota_with_affinity_and_base_url_and_leases(
            &store,
            Arc::new(MemorySessionAffinity::default()),
            server.uri(),
            Arc::clone(&leases),
            0,
        );
        let kind = ProviderKind::new("openai").unwrap();
        let key = ClientApiKeyId::new("key_openai_contract").unwrap();
        let pin = NativeContinuationPin::new(
            PreviousResponseId::new("resp_previous"),
            PreviousResponseId::new("resp_previous"),
            key.clone(),
            kind,
            owner.clone(),
        );
        let select = |attempt, excluded, timeout| {
            let context = AttemptContext::new(
                RequestAttemptContext::new(
                    ModelRequestId::new("req_queue_recovery").unwrap(),
                    key.clone(),
                ),
                NonZeroU32::MIN,
                SystemTime::now() + Duration::from_secs(10),
                account_policy()
                    .with_account_affinity(mode)
                    .with_queue(ConcurrencyQueuePolicy {
                        max_waiting: 3,
                        timeout,
                    }),
                AccountAttemptContext::new(excluded, None, None)
                    .with_account_scope(contract_account_scope()),
                Some(ContinuationBinding::Pinned(pin.clone())),
                CancellationToken::new(),
            )
            .with_continuation_attempt(attempt);
            Arc::clone(&provider).execute(
                planned_request("openai", quota_continuation_operation(true)),
                context,
            )
        };
        let native = select(
            ContinuationAttempt::Native,
            BTreeSet::new(),
            Duration::from_millis(30),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(native.kind(), ProviderErrorKind::ConcurrencyQueueTimeout);
        assert_eq!(
            native.continuation_recovery_disposition(),
            Some(ContinuationRecoveryDisposition::ClientReplayRequired)
        );
        assert!(native.client_visible_upstream_error().is_none());

        for busy in [true, false] {
            *leases.busy.lock().unwrap() = busy;
            let replacement = tokio::time::timeout(
                Duration::from_secs(1),
                select(
                    ContinuationAttempt::RotateForClientReplay(
                        ClientReplayTrigger::AccountQueueTimeout,
                    ),
                    BTreeSet::from([owner.clone()]),
                    Duration::from_secs(5),
                ),
            )
            .await
            .expect("replacement must not queue")
            .err()
            .unwrap();
            assert_eq!(replacement.send_state(), UpstreamSendState::NotSent);
            assert_eq!(
                replacement
                    .client_visible_upstream_error()
                    .and_then(|e| e.code()),
                (!busy).then_some("previous_response_not_found")
            );
        }
        assert!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .all(|r| !r.url.path().ends_with("/responses"))
        );
    }
}

#[tokio::test]
async fn client_replay_rotation_without_session_identity_does_not_select_or_send() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    let error = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request("openai", generate_operation()),
            pinned_continuation_context(
                "req_unbound_rotation",
                "acct_provider_contract",
                "client-previous",
                "upstream-previous",
                2,
                ContinuationAttempt::RotateForClientReplay(ClientReplayTrigger::RetryAfterExceeded),
            ),
        )
        .await
        .err()
        .expect("without a binding the next full request cannot follow a replacement account");
    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn continuation_full_client_replay_selects_another_account() {
    for (capacity, late_interrupt) in [(false, false), (false, true), (true, false)] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_provider_contract").await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let full_input = json!([
            {"role":"user","content":"hello"},
            {"role":"assistant","content":"first answer"},
            {"role":"user","content":"continue"},
        ]);
        let expected_input = full_input.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = accept_codex_test_websocket(socket).await;
            ws.next().await.unwrap().unwrap();
            for event in [
                json!({"type":"response.created","response":{"id":"resp_previous","model":"gpt-5.4"}}),
                json!({"type":"response.completed","response":{"id":"resp_previous","model":"gpt-5.4","status":"completed","output":[]}}),
            ] {
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
            let delta: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(delta["previous_response_id"], "resp_previous");
            assert_eq!(
                delta["input"],
                json!([{"role":"user","content":"continue"}])
            );
            if late_interrupt {
                // 上一轮完成后才收到中断失败回执，不能算作本轮交付
                let reply = json!({
                    "type":"response.interrupt.failed", "response_id":"resp_previous",
                    "error":{"type":"invalid_request_error", "code":"response_not_in_progress", "param":"response_id"}
                });
                ws.send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
            let failure = if capacity {
                json!({"type":"error","error":{"type":"service_unavailable_error","code":"server_is_overloaded","message":"Our servers are currently overloaded. Please try again later.","headers":{"retry-after":"309","retry-after-ms":"309000"}}})
            } else {
                json!({"type":"error","status":429,"error":{"type":"usage_limit_reached","code":"usage_limit_reached","message":"You have reached your usage limit."}})
            };
            ws.send(Message::Text(failure.to_string().into()))
                .await
                .unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = accept_codex_test_websocket(socket).await;
            let replay: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert!(replay.get("previous_response_id").is_none());
            assert_eq!(replay["input"], expected_input);
            for event in [
                json!({"type":"response.created","response":{"id":"resp_replayed","model":"gpt-5.4"}}),
                json!({"type":"response.completed","response":{"id":"resp_replayed","model":"gpt-5.4","status":"completed","output":[]}}),
            ] {
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let provider = provider_with_base_url(&store, base_url);
        let first = Operation::Generate(generate_with_persisted_session_context(
            "acct_provider_contract",
            "conversation-quota",
            "quota-replay",
            "turn",
        ));
        let mut stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", first),
                context("req_quota_first", CancellationToken::new()),
            )
            .await
            .unwrap();
        assert_eq!(
            stream.metadata().provider_account_id().as_str(),
            "acct_provider_contract"
        );
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        drop(stream);
        let mut stream = Arc::clone(&provider)
            .execute(
                planned_request("openai", quota_continuation_operation(true)),
                context("req_quota_delta", CancellationToken::new())
                    .with_continuation_attempt(ContinuationAttempt::Native),
            )
            .await
            .unwrap();
        let mut error = loop {
            match stream.next().await {
                Some(Ok(event)) => assert!(!event.has_client_event()),
                Some(Err(error)) => break error,
                None => panic!("expected quota rejection"),
            }
        };
        drop(stream);
        assert!(error.replay_is_safe());
        assert_eq!(
            error.continuation_recovery_disposition(),
            Some(ContinuationRecoveryDisposition::ClientReplayRequired)
        );
        create_account(&store, "acct_affinity_switch_b").await;
        if capacity {
            assert_eq!(error.kind(), ProviderErrorKind::UpstreamCapacityUnavailable);
            assert_eq!(error.retry_after(), Some(Duration::from_secs(309)));
            assert!(!error.take_atomic_client_events().is_empty());
            let owner = ProviderAccountId::new("acct_provider_contract").unwrap();
            let kind = ProviderKind::new("openai").unwrap();
            let pin = NativeContinuationPin::new(
                PreviousResponseId::new("resp_previous"),
                PreviousResponseId::new("resp_previous"),
                ClientApiKeyId::new("key_openai_contract").unwrap(),
                kind.clone(),
                owner.clone(),
            )
            .with_scope(
                gateway_core::engine::continuation::NativeContinuationScope::ConnectionLocal,
            );
            let rotate = AttemptContext::new(
                RequestAttemptContext::new(
                    ModelRequestId::new("req_capacity_rotate").unwrap(),
                    ClientApiKeyId::new("key_openai_contract").unwrap(),
                ),
                NonZeroU32::new(2).unwrap(),
                SystemTime::now() + Duration::from_secs(5),
                account_policy(),
                AccountAttemptContext::new(
                    BTreeSet::from([owner.clone()]),
                    None,
                    Some(ProviderAccountStateOwner::new(kind, owner)),
                )
                .with_account_scope(contract_account_scope()),
                Some(ContinuationBinding::Pinned(pin)),
                CancellationToken::new(),
            )
            .with_continuation_attempt(ContinuationAttempt::RotateForClientReplay(
                ClientReplayTrigger::RetryAfterExceeded,
            ));
            error = Arc::clone(&provider)
                .execute(
                    planned_request("openai", quota_continuation_operation(true)),
                    rotate,
                )
                .await
                .err()
                .expect("rotation requests full client replay without sending delta");
            assert_eq!(
                error.continuation_unavailable_reason(),
                Some("account_rotated")
            );
            assert_ne!(
                store
                    .account("acct_provider_contract")
                    .unwrap()
                    .quota()
                    .access(),
                QuotaAccessState::Exhausted
            );
        } else {
            assert_eq!(
                store
                    .account("acct_provider_contract")
                    .unwrap()
                    .quota()
                    .access(),
                QuotaAccessState::Exhausted
            );
        }
        assert_eq!(
            error.client_visible_upstream_error().unwrap().code(),
            Some("previous_response_not_found")
        );
        assert!(error.take_atomic_client_events().is_empty());
        assert!(
            error
                .client_visible_upstream_response()
                .unwrap()
                .headers()
                .iter()
                .all(|header| !header.name().eq_ignore_ascii_case("retry-after")
                    && !header.name().eq_ignore_ascii_case("retry-after-ms"))
        );
        // 客户端重建完整历史，保留同一会话标识；选号必须使用替代账号
        let replay = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", json!({"model":"gpt-5.4","session_id":"quota-replay","thread_id":"quota-replay","input":full_input}).as_object().unwrap().clone()).unwrap(),
    ));
        let mut stream = provider
            .execute(
                planned_request("openai", replay),
                context("req_quota_full", CancellationToken::new()),
            )
            .await
            .unwrap();
        assert_eq!(
            stream.metadata().provider_account_id().as_str(),
            "acct_affinity_switch_b"
        );
        let mut completed = false;
        while let Some(event) = stream.next().await {
            completed |= event
                .unwrap()
                .canonical_facts()
                .iter()
                .any(|fact| matches!(fact, GatewayEvent::Completed(_)));
        }
        assert!(completed);
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn fast_policy_changes_preserve_the_websocket_continuation_and_meter_each_outbound_tier() {
    const ACCOUNT: &str = "acct_provider_contract";
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, ACCOUNT).await;
    seed_service_tiers(&store, ACCOUNT, "gpt-6.1-sol", &["priority", "ultrafast"]).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut websocket =
            crate::transport::accept_codex_test_websocket_with(socket, |request, response| {
                // 提示头只在首次握手发送；后续档位由各自 response.create 正文指定
                assert_eq!(
                    request.headers()["x-codex-routing-hint"],
                    "model=gpt-6.1-sol;tier=default"
                );
                response.headers_mut().insert(
                    "sec-websocket-extensions",
                    "permessage-deflate".parse().unwrap(),
                );
            })
            .await;
        for (index, tier) in ["default", "priority", "ultrafast", "default"]
            .into_iter()
            .enumerate()
        {
            let message = websocket.next().await.unwrap().unwrap();
            let frame: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            assert_eq!(frame["type"], "response.create");
            assert_eq!(
                frame.get("service_tier").and_then(Value::as_str),
                Some(tier)
            );
            assert_eq!(
                frame.get("previous_response_id").cloned(),
                index
                    .checked_sub(1)
                    .map(|previous| json!(format!("resp_fast_turn_{previous}")))
            );
            websocket.send(Message::Text(json!({
                "type":"response.created", "response":{"id":format!("resp_fast_turn_{index}"),"model":"gpt-6.1-sol"}
            }).to_string().into())).await.unwrap();
            websocket.send(Message::Text(json!({
                "type":"response.completed", "response":{
                    "id":format!("resp_fast_turn_{index}"), "model":"gpt-6.1-sol", "status":"completed", "output":[],
                    "service_tier":"priority", "usage":{"input_tokens":100,"output_tokens":10,"input_tokens_details":{"cached_tokens":25,"cache_write_tokens":0},"total_tokens":110}
                }
            }).to_string().into())).await.unwrap();
        }
        assert!(
            timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "all four turns must use the same upstream connection"
        );
    });
    let provider = provider_with_catalog_and_base_url(&store, base_url).await;
    let mut session_state = ProviderSessionState::new(
        "openai",
        Map::from_iter([
            ("account_id".to_owned(), json!(ACCOUNT)),
            (
                "conversation_id".to_owned(),
                json!("fast-policy-continuation"),
            ),
            ("continuation_scope".to_owned(), json!("connection_local")),
        ]),
    )
    .unwrap();
    for (index, (fast_mode, requested, tier, cost)) in [
        (FastMode::Default, Some("default"), "default", 2_525_000),
        (FastMode::Enabled, Some("default"), "priority", 5_050_000),
        (FastMode::Ultrafast, None, "ultrafast", 15_150_000),
        (FastMode::Disabled, Some("priority"), "default", 2_525_000),
    ]
    .into_iter()
    .enumerate()
    {
        let previous = index
            .checked_sub(1)
            .map(|index| format!("resp_fast_turn_{index}"));
        let mut body = json!({"model":"gpt-6.1-sol","input":"next turn","store":false});
        if let Some(requested) = requested {
            body["service_tier"] = json!(requested);
        }
        if let Some(previous) = &previous {
            body["previous_response_id"] = json!(previous);
        }
        let operation = Operation::Generate(
            GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object("openai", body.as_object().unwrap().clone())
                    .unwrap()
                    // 与客户端 WebSocket 一致，首轮也禁止按快路径预算降级到 HTTP
                    .with_context(Map::from_iter([
                        ("use_websocket".to_owned(), json!(true)),
                        (
                            "downstream_websocket_connection_id".to_owned(),
                            json!("ws_fast_policy_continuation"),
                        ),
                    ])),
            )
            .with_provider_session_state(session_state.clone()),
        );
        let account = ProviderAccountId::new(ACCOUNT).unwrap();
        let provider_kind = ProviderKind::new("openai").unwrap();
        let key = ClientApiKeyId::new("key_openai_contract").unwrap();
        let binding = previous.as_ref().map(|previous| {
            ContinuationBinding::Pinned(NativeContinuationPin::new(
                PreviousResponseId::new(previous),
                PreviousResponseId::new(previous),
                key.clone(),
                provider_kind.clone(),
                account.clone(),
            ))
        });
        let context = AttemptContext::new(
            RequestAttemptContext::new(
                ModelRequestId::new(format!("req_fast_turn_{index}")).unwrap(),
                key,
            ),
            NonZeroU32::new(1).unwrap(),
            SystemTime::now() + Duration::from_secs(30),
            account_policy(),
            AccountAttemptContext::new(
                BTreeSet::new(),
                None,
                Some(ProviderAccountStateOwner::new(provider_kind, account)),
            )
            .with_account_scope(Arc::new(
                contract_account_scope()
                    .as_ref()
                    .clone()
                    .with_fast_mode_override(Some(fast_mode)),
            )),
            binding,
            CancellationToken::new(),
        )
        .with_continuation_attempt(if previous.is_some() {
            ContinuationAttempt::Native
        } else {
            ContinuationAttempt::None
        });
        let mut stream = Arc::clone(&provider)
            .execute(
                planned_request_for_model("openai", operation, "gpt-6.1-sol"),
                context,
            )
            .await
            .unwrap();
        let mut costs = Vec::new();
        let mut pool = None;
        let mut observed_tier = None;
        while let Some(event) = timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
        {
            let event = event.unwrap();
            if let Some(update) = event.session_update() {
                session_state = update.clone();
            }
            if let Some(observation) = event.response_observation() {
                pool = observation.websocket_pool().or(pool);
                observed_tier = observation
                    .service_tier()
                    .map(str::to_owned)
                    .or(observed_tier);
            }
            for fact in event.canonical_facts() {
                if let GatewayEvent::CalculatedCost(cost) = fact {
                    costs.push(cost.total().amount().scaled());
                }
            }
        }
        assert_eq!(
            pool,
            Some(if index == 0 {
                WebSocketPoolKind::New
            } else {
                WebSocketPoolKind::Reuse
            })
        );
        assert_eq!(observed_tier.as_deref(), Some(tier));
        assert_eq!(costs, vec![cost]);
    }
    server.await.unwrap();
}

#[tokio::test]
async fn oauth_http_transport_overrides_websocket_preference_and_delivers_terminal_event() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    store.set_oauth_transport(
        "acct_provider_contract",
        provider_openai::credential::ResponsesTransport::Http,
    );
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .and(header("authorization", "Bearer at-acct_provider_contract"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(CAPTURE_COMPLETED_SSE, "text/event-stream"),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            json!({"model":"gpt-5.4", "input":"hello", "stream":true})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap()
        .with_context(Map::from_iter([("use_websocket".to_owned(), json!(true))])),
    ));
    let mut stream = provider_with_base_url(&store, upstream.uri())
        .execute(
            planned_request("openai", operation),
            context("req_oauth_http", CancellationToken::new()),
        )
        .await
        .unwrap();
    assert_eq!(stream.metadata().transport().as_str(), "http_sse");
    let mut completed = false;
    while let Some(event) = stream.next().await {
        completed |= event
            .unwrap()
            .wire_event()
            .is_some_and(|wire| wire.data()["type"] == "response.completed");
    }
    assert!(completed, "HTTP/SSE must deliver a terminal response");
    assert_eq!(
        upstream.received_requests().await.unwrap().len(),
        1,
        "no WebSocket attempt or replay"
    );
}

#[tokio::test]
async fn oauth_http_transport_rejects_websocket_only_warmup_without_sending() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    store.set_oauth_transport(
        "acct_provider_contract",
        provider_openai::credential::ResponsesTransport::Http,
    );
    let upstream = MockServer::start().await;
    let warmup = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            json!({"model":"gpt-5.4", "input":[], "store":false, "generate":false})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap(),
    ));
    assert!(
        provider_with_base_url(&store, upstream.uri())
            .execute(
                planned_request("openai", warmup),
                diagnostic_context("req_oauth_warmup", "acct_provider_contract")
            )
            .await
            .is_err()
    );
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn websocket_selection_distinguishes_http_only_accounts_from_exhausted_quota() {
    for (http_enabled, http_exhausted, with_exhausted_ws) in [
        (true, false, false),
        (true, false, true),
        (true, true, true),
        (false, false, true),
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account_with_enabled(&store, "acct_provider_contract", http_enabled).await;
        store.set_oauth_transport(
            "acct_provider_contract",
            provider_openai::credential::ResponsesTransport::Http,
        );
        if http_exhausted {
            exhaust_account_quota(&store, "acct_provider_contract").await;
        }
        if with_exhausted_ws {
            create_account(&store, "acct_scope_new").await;
            exhaust_account_quota(&store, "acct_scope_new").await;
        }
        let upstream = MockServer::start().await;
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(
                "openai",
                json!({"model":"gpt-5.4", "input":"hello", "store":false, "stream":true})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .unwrap()
            .with_context(Map::from_iter([
                ("use_websocket".to_owned(), json!(true)),
                (
                    "downstream_websocket_connection_id".to_owned(),
                    json!("client-connection"),
                ),
            ])),
        ));
        let result = provider_with_base_url(&store, upstream.uri())
            .execute(
                planned_request("openai", operation),
                context("req_oauth_http_ws_chain", CancellationToken::new()),
            )
            .await;
        let Err(error) = result else {
            panic!("connection-local chain needs an upstream WebSocket")
        };
        if http_enabled && !http_exhausted {
            assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
            let gateway = gateway_core::error::GatewayError::from_provider(&error);
            assert_eq!(
                gateway.client_error_code(),
                Some("websocket_account_unavailable")
            );
            assert!(gateway.client_message().contains("HTTP/SSE"));
            assert_eq!(
                gateway.client_message().contains("exhausted their quota"),
                with_exhausted_ws
            );
            assert_eq!(
                gateway
                    .diagnostic()
                    .and_then(gateway_core::error::ProviderDiagnostic::code),
                Some("websocket_account_unavailable")
            );
        } else {
            assert_eq!(error.kind(), ProviderErrorKind::AccountPoolQuotaExhausted);
            assert!(error.client_visible_upstream_error().is_none());
        }
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert!(upstream.received_requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn invalid_oauth_candidate_does_not_block_another_websocket_account() {
    use gateway_core::account::{NewProviderAccount, PlaintextCredential};

    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_affinity").await;
    create_account(&store, "acct_provider_contract").await;
    let invalid = store.account("acct_affinity").unwrap();
    store.delete_account(invalid.id()).await.unwrap();
    store
        .create_account(NewProviderAccount {
            account: invalid,
            credential: PlaintextCredential::new(Map::new()),
            model_access: None,
        })
        .await
        .unwrap();

    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            json!({"model":"gpt-5.4", "input":"hello", "store":false, "stream":true})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap()
        .with_context(Map::from_iter([(
            "downstream_websocket_connection_id".to_owned(),
            json!("client-connection"),
        )])),
    ));
    let stream = provider_with_base_url(&store, OFFICIAL_CODEX_BASE_URL.to_owned())
        .execute(
            planned_request("openai", operation),
            context("req_oauth_ws_valid_pool", CancellationToken::new()),
        )
        .await
        .expect("healthy account remains eligible");
    assert_eq!(
        stream.metadata().provider_account_id().as_str(),
        "acct_provider_contract"
    );
}

#[tokio::test]
async fn transient_socks_openings_offer_same_account_http_retry_and_send_one_payload() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!("socks5h://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for opening in 0..3 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut greeting = [0_u8; 2];
            socket.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting[0], 5);
            let mut methods = vec![0; usize::from(greeting[1])];
            socket.read_exact(&mut methods).await.unwrap();
            if opening < 2 {
                continue;
            }
            socket.write_all(&[5, 0]).await.unwrap();
            let mut connect = [0_u8; 4];
            socket.read_exact(&mut connect).await.unwrap();
            assert_eq!(connect, [5, 1, 0, 3]);
            let length = socket.read_u8().await.unwrap();
            let mut target = vec![0; usize::from(length) + 2];
            socket.read_exact(&mut target).await.unwrap();
            socket
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 80])
                .await
                .unwrap();
            read_http_request(&mut socket).await;
            let body = CAPTURE_COMPLETED_SSE;
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        }
    });
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    store.set_egress(
        "acct_provider_contract",
        Some(gateway_core::account::OutboundProxy::parse(&proxy).unwrap()),
        None,
    );
    let provider = provider_with_base_url(&store, "http://upstream.invalid".to_owned());
    let context = fallback_transport_context("req_socks_recovery");
    for opening in 0..3 {
        let mut stream = provider
            .clone()
            .execute(
                planned_request("openai", generate_operation()),
                context.clone(),
            )
            .await
            .unwrap();
        let mut failure = None;
        while let Some(event) = stream.next().await {
            if let Err(error) = event {
                failure = Some(error);
                break;
            }
        }
        if opening < 2 {
            let failure = failure.expect("SOCKS negotiation must fail before payload");
            assert_eq!(failure.send_state(), UpstreamSendState::NotSent);
            assert!(matches!(
                failure.pre_delivery_retry(),
                Some(PreDeliveryRetry::SameAccountConnectionRetry {
                    transport: AttemptTransport::Fallback
                })
            ));
        } else {
            assert!(failure.is_none());
        }
    }
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn lost_http_response_after_payload_does_not_request_connection_replay() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_http_request(&mut socket).await;
    });
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let mut stream = provider_with_base_url(&store, base)
        .execute(
            planned_request("openai", generate_operation()),
            fallback_transport_context("req_response_lost"),
        )
        .await
        .unwrap();
    let mut failure = None;
    while let Some(event) = stream.next().await {
        if let Err(error) = event {
            failure = Some(error);
            break;
        }
    }
    let failure = failure.unwrap();
    assert_ne!(failure.send_state(), UpstreamSendState::NotSent);
    assert!(!matches!(
        failure.pre_delivery_retry(),
        Some(PreDeliveryRetry::SameAccountConnectionRetry { .. })
    ));
    server.await.unwrap();
}

#[tokio::test]
async fn stalled_proxy_connections_share_thirty_seconds_instead_of_resetting_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!("socks5h://{}", listener.local_addr().unwrap());
    let (accepted, connected) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut accepted = Some(accepted);
        let mut sockets = Vec::new();
        loop {
            sockets.push(listener.accept().await.unwrap().0);
            if let Some(accepted) = accepted.take() {
                let _ = accepted.send(());
            }
        }
    });
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    store.set_egress(
        "acct_provider_contract",
        Some(gateway_core::account::OutboundProxy::parse(&proxy).unwrap()),
        None,
    );
    let provider = provider_with_base_url(&store, "http://upstream.invalid".to_owned());
    let context = AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new("req_socks_timeout").unwrap(),
            ClientApiKeyId::new("key_openai_contract").unwrap(),
        )
        .with_request_location(Some(global_request_location()))
        .with_connection_budget(
            gateway_core::engine::connection::ConnectionBudget::with_clock(|| {
                tokio::time::Instant::now().into_std()
            }),
        ),
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(30),
        account_policy(),
        AccountAttemptContext::new(BTreeSet::new(), None, None)
            .with_account_scope(contract_account_scope()),
        None,
        CancellationToken::new(),
    )
    .with_transport(AttemptTransport::Fallback);
    let started = tokio::time::Instant::now();
    let execution_context = context.clone();
    let execution = tokio::spawn(async move {
        timeout(Duration::from_secs(32), async {
            for _ in 0..4 {
                let mut stream = provider
                    .clone()
                    .execute(
                        planned_request("openai", generate_operation()),
                        execution_context.clone(),
                    )
                    .await
                    .unwrap();
                let mut failure = None;
                while let Some(event) = stream.next().await {
                    if let Err(error) = event {
                        failure = Some(error);
                        break;
                    }
                }
                let failure = failure.unwrap();
                assert_eq!(failure.kind(), ProviderErrorKind::Timeout);
                assert_eq!(failure.send_state(), UpstreamSendState::NotSent);
            }
        })
        .await
        .expect("shared recovery window must not become four 15-second timeouts");
    });
    timeout(Duration::from_secs(5), connected)
        .await
        .expect("proxy accepted the real socket")
        .unwrap();
    // 先确认真实连接已建立，再推进共享预算与 transport 的同一单调时钟
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(29)).await;
    execution.await.unwrap();
    assert!(started.elapsed() >= Duration::from_secs(25));
    assert!(context.connection_budget().exhausted());
    server.abort();
    let _ = server.await;
}

pub(crate) async fn assert_local_connection_capacity_is_not_an_upstream_failure() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    // 显式出口使 Provider 使用生产建连层，而不是测试注入的裸 reqwest client
    store.set_egress(
        "acct_provider_contract",
        Some(gateway_core::account::OutboundProxy::parse("http://127.0.0.1:9").unwrap()),
        None,
    );
    let mut stream = provider_with_base_url(&store, "http://127.0.0.1:9".to_owned())
        .execute(
            planned_request("openai", generate_operation()),
            fallback_transport_context("req_local_capacity"),
        )
        .await
        .unwrap();
    let mut failure = None;
    while let Some(event) = stream.next().await {
        if let Err(error) = event {
            failure = Some(error);
            break;
        }
    }
    let failure = failure.unwrap();
    assert_eq!(
        failure.kind(),
        ProviderErrorKind::ProviderInfrastructureUnavailable
    );
    assert_eq!(failure.send_state(), UpstreamSendState::NotSent);
    assert_eq!(failure.diagnostic().unwrap().stage(), Some("admission"));
    assert_eq!(
        failure.diagnostic().unwrap().code(),
        Some("local_connection_capacity")
    );
    assert!(failure.pre_delivery_retry().is_none());
}

#[tokio::test]
async fn downstream_client_markers_preserve_instruction_content() {
    let original = "You are Grok released by xAI.\nKeep tool names and examples.";
    for api_key in [false, true] {
        for content in [
            json!(original),
            json!([
                {"type": "input_text", "text": original, "future": "keep"},
                {"type": "input_text", "text": "Keep the second block."}
            ]),
        ] {
            let body = json!({
                "model": "gpt-5.4", "store": false, "stream": true,
                "instructions": original,
                "input": [
                    {"type": "message", "role": "developer", "content": content},
                    {"type": "message", "role": "user", "content": original}
                ],
                "tools": [{"type": "function", "name": "echo", "description": original}]
            })
            .as_object()
            .unwrap()
            .clone();
            let context = Map::from_iter([(
                "opaque_request_headers".to_owned(),
                json!([["X-Grok-Model-Override", STANDARD.encode(b"test")]]),
            )]);
            let sent = capture_client_request(body.clone(), context, api_key).await;
            let mut expected = body;
            if !api_key {
                expected.insert("request_country".to_owned(), Value::Null);
            }
            assert_eq!(sent, expected);
        }
    }
}

async fn capture_client_request(
    body: Map<String, Value>,
    mut protocol_context: Map<String, Value>,
    api_key: bool,
) -> Map<String, Value> {
    let server = MockServer::start().await;
    let path = if api_key {
        "/responses"
    } else {
        "/codex/responses"
    };
    Mock::given(method("POST"))
        .and(wiremock::matchers::path(path))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(CAPTURE_COMPLETED_SSE, "text/event-stream"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let store = Arc::new(MemoryAccountStore::default());
    if api_key {
        store
            .seed_api_key(
                "acct_provider_contract",
                server.uri(),
                provider_openai::credential::ResponsesTransport::Http,
            )
            .await;
    } else {
        create_account(&store, "acct_provider_contract").await;
    }
    protocol_context.insert("use_websocket".to_owned(), json!(false));
    let payload = ProtocolPayload::json_object("openai", body)
        .expect("OpenAI payload")
        .with_context(protocol_context);
    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            planned_request(
                "openai",
                Operation::Generate(GenerateRequest::from_protocol_payload(payload)),
            ),
            context("req_client_body", CancellationToken::new()),
        )
        .await
        .expect("request preparation");
    while let Some(event) = stream.next().await {
        event.expect("successful upstream completion");
    }
    let requests = server.received_requests().await.expect("captured requests");
    assert_eq!(requests.len(), 1);
    let mut sent = captured_request_body(&requests[0])
        .as_object()
        .expect("request object")
        .clone();
    // 每次测试创建不同账号，账号绑定的安装标识由独立身份合同覆盖
    // 这里只比较下游兼容对业务正文的影响
    sent.remove("client_metadata");
    sent
}

#[tokio::test]
async fn public_catalog_filters_each_api_account_before_union_and_preserves_route_planning() {
    use gateway_core::account::{AccountModelAccess, AccountModelAccessMode};
    use gateway_core::engine::provider::{Provider, ProviderRegistry};
    use gateway_core::routing::snapshot::{
        RuntimeSnapshotCompiler, SnapshotFacts, SnapshotProviderAccountFacts, SnapshotStoreError,
        SnapshotStorePort,
    };

    struct CatalogStore(SnapshotFacts);
    impl SnapshotStorePort for CatalogStore {
        fn load_snapshot_facts(&self) -> BoxFuture<'_, Result<SnapshotFacts, SnapshotStoreError>> {
            Box::pin(async { Ok(self.0.clone()) })
        }
        fn current_config_revision(
            &self,
        ) -> BoxFuture<'_, Result<ConfigRevision, SnapshotStoreError>> {
            Box::pin(async { Ok(self.0.config_revision()) })
        }
    }

    let first = MockServer::start().await;
    let second = MockServer::start().await;
    let store = Arc::new(MemoryAccountStore::default());
    for (id, server, models) in [
        (
            "acct_aggregator",
            &first,
            vec!["gpt-5.4", "deepseek-v4.1-flash", "kimi-k2.5"],
        ),
        ("acct_gpt", &second, vec!["gpt-5.4"]),
    ] {
        store
            .seed_api_key(
                id,
                server.uri(),
                provider_openai::credential::ResponsesTransport::Http,
            )
            .await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": models.into_iter().map(|id| json!({"id": id})).collect::<Vec<_>>()
            })))
            .expect(1)
            .mount(server)
            .await;
    }
    let provider = provider_with_catalog_and_base_url(&store, first.uri()).await;
    let registry = Arc::new(ProviderRegistry::new([provider as Arc<dyn Provider>]).unwrap());
    let policy = |mode, models: &[&str]| {
        AccountModelAccess::new(mode, models.iter().map(|id| (*id).to_owned()).collect()).unwrap()
    };
    for (a_policy, b_policy) in [
        (
            policy(
                AccountModelAccessMode::Allowlist,
                &["gpt-5.4", "deepseek-v4.1-flash"],
            ),
            AccountModelAccess::all(),
        ),
        (
            policy(AccountModelAccessMode::Denylist, &["kimi-k2.5"]),
            AccountModelAccess::all(),
        ),
        (
            policy(
                AccountModelAccessMode::Allowlist,
                &["gpt-5.4", "deepseek-v4.1-flash"],
            ),
            policy(AccountModelAccessMode::Allowlist, &["gpt-5.4"]),
        ),
    ] {
        let revision = ConfigRevision::new(1).unwrap();
        let facts = SnapshotFacts::new(
            revision,
            revision,
            SettingsValues::new(
                3,
                "smart",
                BTreeMap::from([
                    ("gpt-public".into(), "gpt-5.4".into()),
                    ("kimi-public".into(), "kimi-k2.5".into()),
                ]),
                None,
                None,
            ),
            vec![],
            vec![],
            vec![
                SnapshotProviderAccountFacts::new(
                    ProviderAccountId::new("acct_aggregator").unwrap(),
                    "openai",
                )
                .with_model_access(a_policy),
                SnapshotProviderAccountFacts::new(
                    ProviderAccountId::new("acct_gpt").unwrap(),
                    "openai",
                )
                .with_model_access(b_policy),
            ],
            vec![],
        );
        let snapshot =
            RuntimeSnapshotCompiler::new(Arc::new(CatalogStore(facts)), registry.clone())
                .compile()
                .await
                .unwrap();
        let scope = snapshot.all_account_scope();
        let listed = snapshot.public_models_for_scope(&scope);
        assert_eq!(
            listed.iter().map(PublicModelId::as_str).collect::<Vec<_>>(),
            ["deepseek-v4.1-flash", "gpt-5.4", "gpt-public"]
        );
        assert_eq!(
            snapshot
                .public_model_profiles_for_scope(&scope)
                .iter()
                .map(|profile| profile.model())
                .collect::<Vec<_>>(),
            listed.iter().collect::<Vec<_>>()
        );
        for id in ["kimi-k2.5", "kimi-public"] {
            let model = PublicModelId::new(id).unwrap();
            assert!(!snapshot.contains_public_model_for_scope(&model, &scope));
        }
        // Core 按冻结政策编排路由，具体账号的目录资格由 Provider 在选号时检查
        for id in ["kimi-k2.5", "kimi-public", "not-yet-discovered"] {
            let model = PublicModelId::new(id).unwrap();
            assert_eq!(
                snapshot
                    .plan(
                        &model,
                        &generate_operation(),
                        scope.clone(),
                        &RoutingContext::default()
                    )
                    .is_ok(),
                scope.allows_provider_model(
                    &ProviderKind::new("openai").unwrap(),
                    &snapshot.mapped_model(id)
                )
            );
        }
        let only_gpt = scope.restricted_to(
            &BTreeSet::new(),
            &BTreeSet::from([ProviderAccountId::new("acct_gpt").unwrap()]),
        );
        assert_eq!(
            snapshot
                .public_models_for_scope(&only_gpt)
                .iter()
                .map(PublicModelId::as_str)
                .collect::<Vec<_>>(),
            ["gpt-5.4", "gpt-public"]
        );
    }
}

fn assert_scoped_id(actual: &str, original: &str) {
    assert_ne!(actual, original);
    if let Ok(original) = uuid::Uuid::parse_str(original)
        && original.get_version() == Some(uuid::Version::SortRand)
    {
        let actual = uuid::Uuid::parse_str(actual).expect("scoped UUIDv7");
        assert_eq!(actual.get_version(), Some(uuid::Version::SortRand));
        assert_eq!(actual.get_variant(), uuid::Variant::RFC4122);
        assert_eq!(actual.get_timestamp(), original.get_timestamp());
    } else {
        assert_eq!(actual.len(), 64, "opaque IDs use a fixed length string");
        assert!(actual.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(uuid::Uuid::parse_str(actual).is_err());
    }
}

fn assert_scoped_search_body(actual: &[u8], original: &[u8]) {
    let actual_json: Value = serde_json::from_slice(actual).unwrap();
    let original_json: Value = serde_json::from_slice(original).unwrap();
    let id = actual_json["id"].as_str().unwrap();
    let original_id = original_json["id"].as_str().unwrap();
    assert_scoped_id(id, original_id);
    assert_eq!(
        std::str::from_utf8(actual).unwrap(),
        std::str::from_utf8(original).unwrap().replacen(
            &serde_json::to_string(original_id).unwrap(),
            &serde_json::to_string(id).unwrap(),
            1
        )
    );
}
