//! OpenAI 上游 HTTP、SSE、WebSocket 与客户端画像的测试入口

use std::{
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use futures::{SinkExt, StreamExt};
use gateway_protocol::openai::events::{
    TokenUsage, extract_sse_usage, rate_limits_to_header_pairs,
};
use provider_openai::profile::{
    CodexBundledReleaseProfile, CodexWireProfile, CodexWireProfileState,
};
use provider_openai::transport::protocol::responses::{
    CodexResponsesRequest, PreviousResponseScope,
};
use provider_openai::transport::websocket::{
    CodexWebSocketConnection, CodexWebSocketExchangeError, CodexWebSocketRequest,
    responses_websocket_endpoint,
};
use provider_openai::transport::{
    CodexBackendClient, CodexBackendStreamingResponse, CodexBackendTransport, CodexClientError,
    CodexClientResult, CodexRequestContext, CodexResponseMetadata, CodexTransportDecision,
    CodexTransportMetrics, CodexWebSocketPool, CodexWebSocketPoolConfig, WebSocketPoolDecision,
};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_tungstenite::{
    accept_hdr_async_with_config,
    tungstenite::{
        Message,
        extensions::{ExtensionsConfig, compression::deflate::DeflateConfig},
        handshake::server::{
            Callback, ErrorResponse, Request as WebSocketRequest, Response as WebSocketResponse,
        },
        protocol::WebSocketConfig,
    },
};

mod account_proxy;
mod canonical;
mod catalog;
mod client;
mod connection;
mod diagnostics;
mod endpoints;
mod headers;
mod http_client;
mod latency;
pub(crate) mod privacy;
mod profile_avatar;
mod profile_contract;
mod protocol;
mod proxy_capacity;
mod request;
mod reset_credits;
mod subscription;
mod tls;
mod usage;
mod websocket;
mod websocket_pool;
mod websocket_settings;

pub(crate) fn websocket_accept_config() -> WebSocketConfig {
    let mut extensions = ExtensionsConfig::default();
    extensions.permessage_deflate = Some(DeflateConfig::default());
    let mut config = WebSocketConfig::default();
    config.extensions = extensions;
    config
}

struct TestWebSocketCallback<F>(F);

impl<F> Callback for TestWebSocketCallback<F>
where
    F: FnOnce(&WebSocketRequest, &mut WebSocketResponse) + Unpin,
{
    fn on_request(
        self,
        request: &WebSocketRequest,
        mut response: WebSocketResponse,
    ) -> Result<WebSocketResponse, ErrorResponse> {
        (self.0)(request, &mut response);
        Ok(response)
    }
}

pub(crate) async fn accept_codex_test_websocket(
    stream: TcpStream,
) -> tokio_tungstenite::WebSocketStream<TcpStream> {
    accept_codex_test_websocket_with(stream, |_request, response| {
        response.headers_mut().insert(
            "sec-websocket-extensions",
            "permessage-deflate"
                .parse()
                .expect("valid extension header"),
        );
    })
    .await
}

pub(crate) async fn accept_codex_test_websocket_with<S, F>(
    stream: S,
    callback: F,
) -> tokio_tungstenite::WebSocketStream<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    F: FnOnce(&WebSocketRequest, &mut WebSocketResponse) + Unpin,
{
    accept_hdr_async_with_config(
        stream,
        TestWebSocketCallback(callback),
        Some(websocket_accept_config()),
    )
    .await
    .expect("accept test WebSocket")
}

pub(crate) fn test_wire_profile() -> CodexWireProfileState {
    CodexWireProfileState::new(CodexWireProfile {
        client_kind: provider_openai::profile::selection::ClientKind::Desktop,
        originator: "codex_cli_rs".to_owned(),
        codex_version: "1.2.3".to_owned(),
        desktop_version: "1.2.3".to_owned(),
        desktop_build: "123".to_owned(),
        os_type: "linux".to_owned(),
        os_version: "6.8".to_owned(),
        arch: "x86_64".to_owned(),
        terminal: "transport-test".to_owned(),
        passthrough: false,
        exact_user_agent: None,
        installation_seed: None,
        residency: None,
        account_routing_override: None,
        verified_at: Utc::now(),
    })
}

pub(crate) fn request_context<'a>(
    request_id: &'a str,
    account_id: Option<&'a str>,
) -> CodexRequestContext<'a> {
    CodexRequestContext {
        response_control: None,
        trace: None,
        authorization: "Bearer access-token",
        account_id,
        request_id,
        turn_state: None,
        turn_metadata: None,
        version: None,
        codex_window_id: None,
        parent_thread_id: None,
        cookie_header: None,
        installation_id: None,
        client_api_key_id: None,
        provider_account_id: None,
        session_id: None,
        thread_id: None,
        client_request_id: None,
        account_selection: Default::default(),
    }
}

#[derive(Debug)]
pub(crate) struct CollectedBackendResponse {
    body: String,
    transport: CodexBackendTransport,
    usage: Option<TokenUsage>,
    turn_state: Option<String>,
    set_cookie_headers: Vec<String>,
    rate_limit_headers: Vec<(String, String)>,
    websocket_pool_decision: Option<WebSocketPoolDecision>,
    response_metadata: CodexResponseMetadata,
    transport_metrics: CodexTransportMetrics,
    connection_local_continuation: bool,
}

pub(crate) trait CodexBackendClientTestExt {
    async fn create_response(
        &self,
        request: &CodexResponsesRequest,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<CollectedBackendResponse>;

    async fn create_response_stream(
        &self,
        request: &CodexResponsesRequest,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<CodexBackendStreamingResponse>;

    async fn create_response_with_pool_account_started_at(
        &self,
        request: &CodexResponsesRequest,
        context: CodexRequestContext<'_>,
        pool_account_id: Option<&str>,
        started_at: Instant,
    ) -> CodexClientResult<CollectedBackendResponse>;
}

impl CodexBackendClientTestExt for CodexBackendClient {
    async fn create_response(
        &self,
        request: &CodexResponsesRequest,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<CollectedBackendResponse> {
        let started_at = Instant::now();
        let response = self
            .create_response_stream_with_pool_account(&mut request.clone(), context, None)
            .await?;
        collect_backend_response(response, started_at).await
    }

    async fn create_response_stream(
        &self,
        request: &CodexResponsesRequest,
        context: CodexRequestContext<'_>,
    ) -> CodexClientResult<CodexBackendStreamingResponse> {
        self.create_response_stream_with_pool_account(&mut request.clone(), context, None)
            .await
    }

    async fn create_response_with_pool_account_started_at(
        &self,
        request: &CodexResponsesRequest,
        context: CodexRequestContext<'_>,
        pool_account_id: Option<&str>,
        started_at: Instant,
    ) -> CodexClientResult<CollectedBackendResponse> {
        let response = self
            .create_response_stream_with_pool_account(
                &mut request.clone(),
                context,
                pool_account_id,
            )
            .await?;
        collect_backend_response(response, started_at).await
    }
}

async fn collect_backend_response(
    response: CodexBackendStreamingResponse,
    started_at: Instant,
) -> CodexClientResult<CollectedBackendResponse> {
    let CodexBackendStreamingResponse {
        mut body,
        transport,
        websocket_connection_id: _,
        mut turn_state,
        set_cookie_headers,
        mut rate_limit_headers,
        rate_limit_updates,
        response_metadata_updates,
        websocket_pool_decision,
        diagnostics: _,
        response_metadata,
        mut transport_metrics,
        connection_local_continuation,
        ..
    } = response;
    let mut body_bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        transport_metrics.first_event_ms.get_or_insert_with(|| {
            i64::try_from(started_at.elapsed().as_millis())
                .unwrap_or(i64::MAX)
                .max(1)
        });
        if transport == CodexBackendTransport::WebSocket {
            let raw = std::str::from_utf8(&chunk).unwrap();
            body_bytes.extend_from_slice(
                provider_openai::transport::protocol::websocket::websocket_event_to_sse_frame(raw)
                    .unwrap()
                    .as_bytes(),
            );
        } else {
            body_bytes.extend_from_slice(&chunk);
        }
    }
    if let Some(updates) = rate_limit_updates {
        for update in updates.lock().await.iter() {
            rate_limit_headers.extend(rate_limits_to_header_pairs(&update.rate_limits));
        }
    }
    if let Some(update) = response_metadata_updates {
        let update = update.lock().await;
        turn_state = update.turn_state.clone().or(turn_state);
    }
    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    let usage = extract_sse_usage(&body).map_err(CodexClientError::InvalidSse)?;
    Ok(CollectedBackendResponse {
        body,
        transport,
        usage,
        turn_state,
        set_cookie_headers,
        rate_limit_headers,
        websocket_pool_decision,
        response_metadata,
        transport_metrics,
        connection_local_continuation,
    })
}

async fn execute_response_create_request(
    request: &CodexWebSocketRequest,
) -> CodexClientResult<CollectedBackendResponse> {
    let endpoint = request.connection().endpoint();
    let base_url = endpoint
        .strip_suffix("/codex/responses")
        .unwrap_or(endpoint)
        .replacen("ws://", "http://", 1)
        .replacen("wss://", "https://", 1);
    let mut body = serde_json::from_str::<Map<String, Value>>(request.payload_text())
        .expect("test WebSocket payload should be valid JSON");
    body.remove("type");
    let mut upstream_request = CodexResponsesRequest::from_body(body);
    upstream_request.use_websocket = true;
    let client = CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        base_url,
        test_wire_profile(),
    );
    client
        .create_response(
            &upstream_request,
            request_context("req_test_websocket", Some("chatgpt-account")),
        )
        .await
}

fn codex_request(
    model: impl Into<String>,
    instructions: impl Into<String>,
    input: Vec<Value>,
) -> CodexResponsesRequest {
    CodexResponsesRequest::from_body(codex_request_body(model, instructions, input))
}

fn codex_request_with_prompt_cache_key(
    model: impl Into<String>,
    instructions: impl Into<String>,
    input: Vec<Value>,
    prompt_cache_key: impl Into<String>,
) -> CodexResponsesRequest {
    let mut body = codex_request_body(model, instructions, input);
    body.insert(
        "prompt_cache_key".to_owned(),
        Value::String(prompt_cache_key.into()),
    );
    CodexResponsesRequest::from_body(body)
}

fn encode_request_with_headers(
    body: Map<String, Value>,
    headers: &[(&str, &str)],
) -> CodexResponsesRequest {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use gateway_core::operation::{GenerateRequest, ProtocolPayload};
    use provider_openai::transport::request::encode_generate_request;

    let headers: Vec<_> = headers
        .iter()
        .map(|(name, value)| json!([name, STANDARD.encode(value)]))
        .collect();
    let model = body["model"].as_str().unwrap().to_owned();
    let payload = ProtocolPayload::json_object("openai", body)
        .unwrap()
        .with_context(Map::from_iter([(
            "opaque_request_headers".to_owned(),
            json!(headers),
        )]));
    encode_generate_request(
        &GenerateRequest::from_protocol_payload(payload),
        &model,
        None,
    )
    .unwrap()
}

fn codex_request_body(
    model: impl Into<String>,
    instructions: impl Into<String>,
    input: Vec<Value>,
) -> Map<String, Value> {
    Map::from_iter([
        ("model".to_owned(), Value::String(model.into())),
        (
            "instructions".to_owned(),
            Value::String(instructions.into()),
        ),
        ("input".to_owned(), Value::Array(input)),
    ])
}

fn prepared_websocket_request(base_url: &str) -> CodexWebSocketRequest {
    let request = codex_request("gpt-test", "be brief", Vec::new());
    CodexWebSocketConnection::responses_create_request(
        base_url,
        "dGhlIHNhbXBsZSBub25jZQ==",
        vec![("authorization".to_owned(), "Bearer access-token".to_owned())],
        &request,
    )
    .expect("prepare WebSocket request")
}

fn pooled_websocket_request(conversation_id: &str) -> CodexResponsesRequest {
    let mut request =
        codex_request_with_prompt_cache_key("gpt-test", "be brief", Vec::new(), conversation_id);
    request.set_previous_response_id(Some("resp_previous".to_owned()));
    request.previous_response_scope = Some(PreviousResponseScope::Persisted);
    request.local_conversation_id = Some(conversation_id.to_owned());
    request
}

pub(crate) fn completed_websocket_response(
    response_id: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> String {
    json!({
        "type": "response.completed",
        "response": {
            "id": response_id,
            "object": "response",
            "model": "gpt-test",
            "status": "completed",
            "output": [],
            "usage": {
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
                "total_tokens": input_tokens + output_tokens
            }
        }
    })
    .to_string()
}

fn read_header_names(request: &str) -> Vec<String> {
    request
        .lines()
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| {
            line.split_once(':')
                .map(|(name, _)| name.to_ascii_lowercase())
        })
        .collect()
}

fn read_header_value<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request
        .lines()
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

async fn read_http_request(stream: &mut TcpStream) -> String {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    loop {
        let read = stream.read(&mut buffer).await.expect("read HTTP request");
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            let head_end = request
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .expect("HTTP head terminator");
            request.truncate(head_end + 4);
            break;
        }
    }
    String::from_utf8(request).expect("HTTP request is UTF-8")
}

pub(crate) async fn read_http_request_with_body(stream: &mut TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let read = stream.read(&mut buffer).await.expect("read HTTP request");
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
        if let Some(head_end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&request[..head_end]);
            let content_length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let total = head_end + 4 + content_length;
            while request.len() < total {
                let read = stream.read(&mut buffer).await.expect("read HTTP body");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            break;
        }
    }
    request
}

pub(crate) async fn write_completed_sse_response(stream: &mut TcpStream) {
    let body = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_http_fallback\",\"model\":\"gpt-test\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_http_fallback\",\"model\":\"gpt-test\",\"status\":\"completed\",\"usage\":{\"input_tokens\":3,\"output_tokens\":1,\"total_tokens\":4}}\n\n",
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(response.as_bytes())
        .await
        .expect("write HTTP response");
}

async fn write_empty_http_response(stream: &mut TcpStream) {
    stream
        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
        .await
        .expect("write empty HTTP response");
}

fn websocket_pool_config_for_tests(
    maintenance_interval: Option<Duration>,
) -> CodexWebSocketPoolConfig {
    CodexWebSocketPoolConfig {
        max_age: Duration::from_mins(1),
        maintenance_interval,
        stream_idle_timeout: None,
        ..CodexWebSocketPoolConfig::default()
    }
}

fn assert_substrings_appear_in_order(haystack: &str, needles: &[&str]) {
    let mut offset = 0;
    for needle in needles {
        let relative = haystack[offset..]
            .find(needle)
            .unwrap_or_else(|| panic!("missing ordered substring: {needle}"));
        offset += relative + needle.len();
    }
}
