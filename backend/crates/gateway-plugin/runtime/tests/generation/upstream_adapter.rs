//! 验证插件上游适配的认证、续接、事件交付与计费边界

use std::{
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures::{StreamExt as _, future::BoxFuture};
use gateway_admin::model::plugins::instances::{PluginCapabilityBinding, PluginFailurePolicy};
use gateway_core::{
    account::{AccountSelectionPolicy, CredentialRevision, OutboundProxy, ProviderAccountId},
    engine::{
        AccountAttemptContext, AttemptContext, ModelRequestId, RequestAttemptContext,
        middleware::MiddlewareHeader,
        provider::{EventStream, ProviderCallMetadata},
        upstream_adapter::{
            UpstreamAccountConnection, UpstreamAdapterInvocation, UpstreamAdapterSelection,
        },
    },
    error::{ProviderError, ProviderErrorKind},
    event::GatewayEvent,
    identity::ProviderKind,
    lifecycle::CancellationToken,
    metering::{CalculatedCost, Usage},
    operation::{GenerateRequest, Operation, ProtocolPayload, ProviderSessionState},
    policy::ClientApiKeyId,
    routing::extensions::{ExtensionPreparationPort, ExtensionSetReference},
    routing::{ConfigRevision, UpstreamModelId},
    upstream::{UpstreamSendState, UpstreamTransport},
};
use gateway_plugin_sdk::{Capability, Contributions, Stage};
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

struct Account {
    id: ProviderAccountId,
    revision: u64,
    blocked: AtomicBool,
    failures: AtomicUsize,
}
impl Account {
    fn new() -> Arc<Self> {
        Self::with_identity("acct_one", 1)
    }
    fn with_identity(id: &str, revision: u64) -> Arc<Self> {
        Arc::new(Self {
            id: ProviderAccountId::new(id).unwrap(),
            revision,
            blocked: AtomicBool::new(false),
            failures: AtomicUsize::new(0),
        })
    }
}
impl UpstreamAccountConnection for Account {
    fn account_id(&self) -> &ProviderAccountId {
        &self.id
    }
    fn credential_revision(&self) -> CredentialRevision {
        CredentialRevision::new(self.revision).unwrap()
    }
    fn authentication_kind(&self) -> &str {
        "oauth"
    }
    fn outbound_proxy(&self) -> Option<&OutboundProxy> {
        None
    }
    fn ensure_outbound(&self) -> Result<(), ProviderError> {
        if self.blocked.load(Ordering::Acquire) {
            return Err(ProviderError::new(
                ProviderErrorKind::NoEligibleAccount,
                UpstreamSendState::NotSent,
            ));
        }
        Ok(())
    }
    fn authorization(&self) -> Result<Vec<MiddlewareHeader>, ProviderError> {
        Ok(vec![MiddlewareHeader::new(
            "authorization",
            Bytes::from_static(b"Bearer fixture-native-token"),
        )])
    }
    fn calculate_cost(&self, _: Option<&str>, usage: &Usage) -> Option<CalculatedCost> {
        assert_eq!(usage.input_tokens, Some(7));
        CalculatedCost::from_usd_ticks(123).ok()
    }
    fn record_failure(&self, error: ProviderError) -> BoxFuture<'_, ProviderError> {
        self.failures.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { error })
    }
}

fn configuration(base: &str, streaming: bool) -> Value {
    json!({
        "upstream_registration":{"adapters":[{"id":"example","provider":"openai","base_url":format!("{base}/adapter/"),"paths":[{"path":"responses","purpose":"inference"}],"authentication_kinds":["oauth"],"account_ids":[],"transport":if streaming {"http_sse"} else {"http_json"},"protocol":"openai"}]},
        "upstream_callbacks":[{"method":if streaming {"host.upstream.http.do_stream"} else {"host.upstream.http.do"},"params":{"method":"POST","path":"responses","headers":[["content-type",STANDARD.encode("application/json")]]},"body":"request"}],
        "upstream_events":[
            {"event":{"facts":[{"type":"started","id":"response-one","model":"native-model"}]}},
            {"event":{"facts":[{"type":"usage","usage":{"input_tokens":7,"output_tokens":2}},{"type":"completed","id":"response-one","model":"native-model","reason":"stop"}]},"wire":if streaming {"sse"} else {"http"},"continuation":{"scope":"persisted","upstream_response_id":"private-upstream-id","state":{"cursor":"opaque"}}}
        ]
    })
}

fn websocket_configuration(base: &str) -> Value {
    let mut config = configuration(base, false);
    config["upstream_registration"]["adapters"][0]["transport"] = json!("websocket");
    config["upstream_events"][1]["continuation"]["scope"] = json!("connection_local");
    config["upstream_callbacks"] = json!([
        {"method":"host.upstream.websocket.open","params":{"path":"responses","headers":[]}},
        {"method":"host.upstream.websocket.send","params":{"kind":"text"},"body":"request"},
        {"method":"host.upstream.websocket.read","params":{}}
    ]);
    config
}

async fn setup(
    config: Value,
) -> (
    tempfile::TempDir,
    Arc<super::Store>,
    gateway_plugin_runtime::PluginRuntime,
) {
    setup_with_limits(config, gateway_plugin_runtime::RpcLimits::default()).await
}

async fn setup_with_limits(
    config: Value,
    limits: gateway_plugin_runtime::RpcLimits,
) -> (
    tempfile::TempDir,
    Arc<super::Store>,
    gateway_plugin_runtime::PluginRuntime,
) {
    let (capability, contribution) = crate::support::contribution(
        Capability::UpstreamAdapter,
        vec![Stage::Upstream],
        vec!["openai".into()],
        vec!["openai".into()],
    );
    let contributes = Contributions::from([(capability, contribution)]);
    let (cache, store, runtime) =
        super::setup_with_limits(contributes, Default::default(), limits).await;
    {
        let mut snapshot = store.snapshot.lock().unwrap();
        let instance = &mut snapshot.instances[0];
        instance.configuration = config;
        instance.bindings = vec![PluginCapabilityBinding {
            contribution: "test.example.upstreamAdapter".into(),
            stage: "upstream".into(),
            order: 0,
            failure_policy: PluginFailurePolicy::Reject,
            client_key_ids: vec![],
            account_group_ids: vec![],
            provider_ids: vec!["openai".into()],
            models: vec![],
            event: None,
            identity_bindings: vec![],
        }];
    }
    (cache, store, runtime)
}

fn context(
    runtime: &gateway_plugin_runtime::PluginRuntime,
    generation: &ExtensionSetReference,
    key: &str,
) -> AttemptContext {
    context_with_fast_mode(
        runtime,
        generation,
        key,
        gateway_core::account::FastMode::Default,
    )
}

fn context_with_fast_mode(
    runtime: &gateway_plugin_runtime::PluginRuntime,
    generation: &ExtensionSetReference,
    key: &str,
    mode: gateway_core::account::FastMode,
) -> AttemptContext {
    context_with_body_limit(runtime, generation, key, mode, 64 * 1024 * 1024)
}

fn context_with_body_limit(
    runtime: &gateway_plugin_runtime::PluginRuntime,
    generation: &ExtensionSetReference,
    key: &str,
    mode: gateway_core::account::FastMode,
    bytes: usize,
) -> AttemptContext {
    AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new("req_one").unwrap(),
            ClientApiKeyId::new(key).unwrap(),
        )
        .with_upstream_adapters(runtime.execution_registry().upstream_adapters(generation))
        .with_request_body_limit(bytes),
        NonZeroU32::new(1).unwrap(),
        SystemTime::now() + Duration::from_secs(5),
        AccountSelectionPolicy::new(
            gateway_core::account::RotationStrategy::RoundRobin,
            std::num::NonZeroU32::new(1).unwrap(),
        ),
        AccountAttemptContext::new(Default::default(), None, None).with_account_scope(Arc::new(
            gateway_core::routing::FrozenAccountScope::new(
                Arc::default(),
                gateway_core::routing::ClientRoutingScope::all_accounts(),
            )
            .with_fast_mode_override(Some(mode)),
        )),
        None,
        CancellationToken::new(),
    )
}

fn execute(
    runtime: &gateway_plugin_runtime::PluginRuntime,
    generation: &ExtensionSetReference,
    account: Arc<Account>,
    key: &str,
    previous: Option<ProviderSessionState>,
) -> EventStream {
    let context = context(runtime, generation, key);
    execute_with_context(account, context, previous)
}

fn execute_with_context(
    account: Arc<Account>,
    context: AttemptContext,
    previous: Option<ProviderSessionState>,
) -> EventStream {
    execute_operation(
        account,
        context,
        generate_operation(json!("hello")),
        previous,
    )
}

fn generate_operation(input: Value) -> Operation {
    Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            [
                ("model".into(), json!("native-model")),
                ("input".into(), input),
            ]
            .into_iter()
            .collect(),
        )
        .unwrap(),
    ))
}

fn execute_operation(
    account: Arc<Account>,
    context: AttemptContext,
    mut operation: Operation,
    previous: Option<ProviderSessionState>,
) -> EventStream {
    let provider = ProviderKind::new("openai").unwrap();
    let model = UpstreamModelId::new("native-model").unwrap();
    let adapter = context
        .upstream_adapter_for_account(&provider, &model, &account.id)
        .unwrap()
        .unwrap();
    let metadata = ProviderCallMetadata::new(
        provider,
        model,
        account.id.clone(),
        UpstreamTransport::new(adapter.transport()).unwrap(),
    );
    if let Some(previous) = previous {
        operation = operation.with_provider_session_state(previous);
    }
    adapter.execute(UpstreamAdapterInvocation {
        operation,
        headers: vec![],
        context,
        metadata,
        account,
    })
}

#[tokio::test]
async fn native_model_eligibility_respects_explicit_upstream_adapter_bindings() {
    use gateway_core::engine::ModelRouteScope;
    for models in [json!(["gpt-5.6-luna"]), json!([])] {
        let wildcard = models.as_array().unwrap().is_empty();
        let mut config = configuration("https://example.invalid", false);
        let entry = &mut config["upstream_registration"]["adapters"][0];
        entry["models"] = models;
        entry["account_ids"] = json!(["acct_one"]);
        let (cache, store, runtime) = setup(config).await;
        store.snapshot.lock().unwrap().instances[0].bindings[0].client_key_ids =
            vec!["key-one".into()];
        let generation =
            ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
                .await
                .unwrap();
        let plan = runtime
            .execution_registry()
            .upstream_adapters(&generation)
            .unwrap();
        let provider = ProviderKind::new("openai").unwrap();
        for (key, account, model, native) in [
            ("key-one", "acct_one", "gpt-5.6-luna", false),
            ("key-one", "acct_one", "codex-auto-review", !wildcard),
            ("key-two", "acct_one", "gpt-5.6-luna", true),
            ("key-one", "acct_two", "gpt-5.6-luna", true),
        ] {
            let key = ClientApiKeyId::new(key).unwrap();
            let route = ModelRouteScope {
                client_api_key: &key,
                account_groups: &[],
                extensions: &Default::default(),
                model,
            };
            assert_eq!(
                plan.uses_native_upstream(
                    route,
                    &provider,
                    &ProviderAccountId::new(account).unwrap()
                ),
                native
            );
        }
        drop(plan);
        drop(generation);
        runtime.shutdown().await;
        super::wait_until_empty(cache.path()).await;
    }
}

#[tokio::test]
async fn account_scoped_preselection_keeps_fallback_failures_within_matching_accounts() {
    for fallback_first in [false, true] {
        let mut config = configuration("https://example.invalid", false);
        config["upstream_registration"]["adapters"][0]["account_ids"] = json!(["acct_one"]);
        let (cache, store, runtime) = setup(config).await;
        {
            let mut snapshot = store.snapshot.lock().unwrap();
            let mut fallback = snapshot.instances[0].clone();
            fallback.id = "instance-two".into();
            fallback.name = "Fallback".into();
            fallback.configuration = configuration("https://fallback.invalid", false);
            fallback.configuration["upstream_registration"] = json!(false);
            if fallback_first {
                snapshot.instances.insert(0, fallback);
            } else {
                snapshot.instances.push(fallback);
            }
        }
        let generation =
            ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
                .await
                .unwrap();
        {
            let context = context(&runtime, &generation, "key-one");
            let provider = ProviderKind::new("openai").unwrap();
            let model = UpstreamModelId::new("native-model").unwrap();
            let preselection = context.upstream_adapter(&provider, &model);
            let selected = context.upstream_adapter_for_account(
                &provider,
                &model,
                &ProviderAccountId::new("acct_one").unwrap(),
            );
            if !fallback_first {
                assert!(matches!(
                    preselection.unwrap(),
                    UpstreamAdapterSelection::PendingAccount
                ));
                assert!(selected.unwrap().is_some());
            } else {
                assert_eq!(
                    preselection.unwrap_err().kind(),
                    ProviderErrorKind::Unavailable
                );
                assert_eq!(selected.unwrap_err().kind(), ProviderErrorKind::Unavailable);
            }
            assert_eq!(
                context
                    .upstream_adapter_for_account(
                        &provider,
                        &model,
                        &ProviderAccountId::new("acct_native").unwrap()
                    )
                    .unwrap_err()
                    .kind(),
                ProviderErrorKind::Unavailable
            );
        }
        drop(generation);
        runtime.shutdown().await;
        super::wait_until_empty(cache.path()).await;
    }
}

#[tokio::test]
async fn account_scoped_adapters_share_a_model_without_sharing_their_targets() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    for server in [&first, &second] {
        Mock::given(method("POST"))
            .and(path("/adapter/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(server)
            .await;
    }
    let mut config = configuration(&first.uri(), false);
    let mut second_declaration = config["upstream_registration"]["adapters"][0].clone();
    config["upstream_registration"]["adapters"][0]["account_ids"] = json!(["acct_one"]);
    second_declaration["id"] = json!("second");
    second_declaration["base_url"] = json!(format!("{}/adapter/", second.uri()));
    second_declaration["account_ids"] = json!(["acct_two"]);
    config["upstream_registration"]["adapters"]
        .as_array_mut()
        .unwrap()
        .push(second_declaration);
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let provider = ProviderKind::new("openai").unwrap();
    let model = UpstreamModelId::new("native-model").unwrap();
    {
        let context = context(&runtime, &generation, "key-one");
        assert!(matches!(
            context.upstream_adapter(&provider, &model).unwrap(),
            UpstreamAdapterSelection::PendingAccount
        ));
        assert!(
            context
                .upstream_adapter_for_account(
                    &provider,
                    &model,
                    &ProviderAccountId::new("acct_native").unwrap()
                )
                .unwrap()
                .is_none()
        );
    }
    for (account, expected) in [("acct_one", "example"), ("acct_two", "second")] {
        let mut stream = execute(
            &runtime,
            &generation,
            Account::with_identity(account, 1),
            "key-one",
            None,
        );
        let mut completed = 0;
        let mut adapter = None;
        while let Some(event) = stream.next().await {
            let event = event.unwrap();
            completed += event
                .canonical_facts()
                .iter()
                .filter(|fact| matches!(fact, GatewayEvent::Completed(_)))
                .count();
            if let Some(state) = event.session_update() {
                adapter = Some(state.extension_owner().unwrap().adapter_id.clone());
            }
        }
        assert_eq!(completed, 1);
        assert_eq!(adapter.as_deref(), Some(expected));
    }
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn adapter_preserves_group_fast_mode_in_request_metadata() {
    use gateway_core::account::FastMode;
    for mode in [
        FastMode::Default,
        FastMode::Enabled,
        FastMode::Ultrafast,
        FastMode::Disabled,
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/adapter/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = configuration(&server.uri(), false);
        config["expected_fast_mode"] = json!(mode.as_str());
        let (cache, _, runtime) = setup(config).await;
        let generation =
            ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
                .await
                .unwrap();
        let mut stream = execute_with_context(
            Account::new(),
            context_with_fast_mode(&runtime, &generation, "key-one", mode),
            None,
        );
        let mut completed = 0;
        while let Some(event) = stream.next().await {
            completed += event
                .unwrap()
                .canonical_facts()
                .iter()
                .filter(|fact| matches!(fact, GatewayEvent::Completed(_)))
                .count();
        }
        assert_eq!(completed, 1);
        drop(stream);
        drop(generation);
        runtime.shutdown().await;
        super::wait_until_empty(cache.path()).await;
    }
}

#[tokio::test]
async fn managed_http_checks_the_account_when_the_plugin_sends() {
    let server = MockServer::start().await;
    let (cache, _, runtime) = setup(configuration(&server.uri(), false)).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let account = Account::new();
    let mut stream = execute(&runtime, &generation, Arc::clone(&account), "key-one", None);
    account.blocked.store(true, Ordering::Release);
    let error = stream.next().await.unwrap().unwrap_err();
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert!(server.received_requests().await.unwrap().is_empty());
    drop(stream);
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn managed_websocket_rechecks_after_the_handshake() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = websocket_configuration(&format!("http://{}", listener.local_addr().unwrap()));
    let account = Account::new();
    let selected = Arc::clone(&account);
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        selected.blocked.store(true, Ordering::Release);
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        assert!(matches!(
            ws.next().await,
            None | Some(Err(_) | Ok(tokio_tungstenite::tungstenite::Message::Close(_)))
        ));
    });
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let mut stream = execute(&runtime, &generation, account, "key-one", None);
    let error = stream.next().await.unwrap().unwrap_err();
    assert_eq!(error.send_state(), UpstreamSendState::Sent);
    drop(stream);
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn adapter_http_and_sse_are_cold_authenticated_and_settled_once() {
    for streaming in [false, true] {
        let server = MockServer::start().await;
        let body = if streaming {
            "data: {\"id\":\"response-one\"}\n\n"
        } else {
            "{\"id\":\"response-one\"}"
        };
        Mock::given(method("POST"))
            .and(path("/adapter/responses"))
            .and(header("authorization", "Bearer fixture-native-token"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .expect(1)
            .mount(&server)
            .await;
        let (cache, _, runtime) = setup(configuration(&server.uri(), streaming)).await;
        let generation =
            ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
                .await
                .unwrap();
        let account = Account::new();
        let mut stream = execute(&runtime, &generation, Arc::clone(&account), "key-one", None);
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "构造冷流不能先发送业务请求"
        );
        let mut costs = 0;
        let mut completed = 0;
        let mut state = None;
        while let Some(event) = stream.next().await {
            let mut event = event.unwrap();
            for fact in event.canonical_facts() {
                costs += usize::from(matches!(fact, GatewayEvent::CalculatedCost(_)));
                completed += usize::from(matches!(fact, GatewayEvent::Completed(_)));
            }
            if event.session_update().is_some() {
                state = event.take_session_update();
            }
        }
        assert_eq!((costs, completed), (1, 1));
        let state = state.unwrap();
        assert_eq!(state.extension_owner().unwrap().adapter_id, "example");
        assert_eq!(account.failures.load(Ordering::SeqCst), 0);
        drop(stream);
        drop(generation);
        runtime.shutdown().await;
        super::wait_until_empty(cache.path()).await;
    }
}

#[tokio::test]
async fn adapter_sse_outlives_rpc_budget_and_cancellation_closes_its_resources() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    for cancel in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (started, receiving) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            let head_end = loop {
                if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    break end + 4;
                }
                let count = socket.read(&mut buffer).await.unwrap();
                assert!(count > 0 && request.len() < 16 * 1024);
                request.extend_from_slice(&buffer[..count]);
            };
            let length: usize = std::str::from_utf8(&request[..head_end])
                .unwrap()
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .unwrap()
                .1
                .trim()
                .parse()
                .unwrap();
            while request.len() < head_end + length {
                let count = socket.read(&mut buffer).await.unwrap();
                assert!(count > 0);
                request.extend_from_slice(&buffer[..count]);
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: heartbeat\n\n")
                .await
                .unwrap();
            started.send(()).unwrap();
            for _ in 0..6 {
                tokio::select! {
                    result = socket.read(&mut buffer) => {
                        assert_eq!(result.unwrap(), 0);
                        return false;
                    }
                    () = tokio::time::sleep(Duration::from_millis(200)) => {}
                }
                if socket.write_all(b": heartbeat\n\n").await.is_err() {
                    return false;
                }
            }
            socket.shutdown().await.unwrap();
            true
        });
        let mut config = configuration(&base, true);
        // 此夹具汇总 HTTP 正文后产出规范事件，不把多个心跳伪装成一个 SSE 帧
        config["upstream_events"][1]
            .as_object_mut()
            .unwrap()
            .remove("wire");
        config["call_budgets_ms"] = json!({"upstream":500});
        let (cache, _, runtime) = setup(config).await;
        let generation =
            ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
                .await
                .unwrap();
        let account = Account::new();
        let context = context(&runtime, &generation, "key-one");
        let cancellation = context.cancellation().clone();
        let mut stream = execute_with_context(account.clone(), context, None);
        let consume = async {
            let mut completed = 0;
            while let Some(event) = stream.next().await {
                completed += event?
                    .canonical_facts()
                    .iter()
                    .filter(|fact| matches!(fact, GatewayEvent::Completed(_)))
                    .count();
            }
            Ok::<_, ProviderError>(completed)
        };
        let interrupt = async {
            receiving.await.unwrap();
            tokio::time::sleep(Duration::from_millis(800)).await;
            if cancel {
                cancellation.cancel();
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(consume, interrupt)
        })
        .await
        .unwrap();
        if cancel {
            assert_eq!(result.unwrap_err().kind(), ProviderErrorKind::Cancelled);
        } else {
            assert_eq!(result.unwrap(), 1);
        }
        drop(stream);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .unwrap()
                .unwrap(),
            !cancel
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while Arc::strong_count(&account) != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(generation);
        runtime.shutdown().await;
        super::wait_until_empty(cache.path()).await;
    }
}

#[tokio::test]
async fn adapter_preserves_parsed_and_opaque_websocket_messages() {
    use gateway_plugin_sdk::call::model::{WireEvent, WirePayload};
    let messages = [
        "{ \"type\": \"future.event\", \"value\": 1e3 }".to_owned(),
        "opaque future message".to_owned(),
        format!("{{\"value\":{}0{}}}", "[".repeat(140), "]".repeat(140)),
    ];
    let mut config = configuration("http://127.0.0.1:1", false);
    config["upstream_callbacks"] = json!([]);
    config["upstream_registration"]["adapters"][0]["transport"] = json!("websocket");
    let mut events = vec![config["upstream_events"][0].clone()];
    for message in &messages {
        events.push(json!({"event":{"facts":[],"wire":WireEvent {
            protocol: "openai".into(),
            payload: WirePayload::WebSocket {
                event: None, data: serde_json::from_str(message).ok(), message: message.as_bytes().to_vec(),
            },
        }}}));
    }
    events.push(json!({"event":config["upstream_events"][1]["event"].clone()}));
    config["upstream_events"] = json!(events);
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let mut stream = execute(&runtime, &generation, Account::new(), "key-one", None);
    let mut received = Vec::new();
    while let Some(event) = stream.next().await {
        if let Some(wire) = event.unwrap().wire_event() {
            assert!(wire.raw_sse_frame().is_none());
            received.push(wire.raw_websocket_message().unwrap().to_owned());
        }
    }
    assert_eq!(received, messages);
    drop(stream);
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn managed_http_failure_keeps_host_reason_and_error_kind() {
    let mut config = configuration("http://127.0.0.1:1", false);
    config["upstream_callbacks"][0]["params"]["method"] = json!("invalid method");
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let mut stream = execute(&runtime, &generation, Account::new(), "key-one", None);
    let error = stream.next().await.unwrap().unwrap_err();
    let raw: Value = serde_json::from_str(error.raw_upstream_error().unwrap().as_str()).unwrap();
    assert_eq!(raw["fault"]["details"]["kind"], "invalid_request");
    assert_eq!(raw["fault"]["details"]["reason"], "method");
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    drop(stream);
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn adapter_preserves_observation_updates_and_measures_only_real_output() {
    let mut config = configuration("http://127.0.0.1:1", true);
    config["upstream_callbacks"] = json!([]);
    config["upstream_events"] = json!([
        {"event":{"facts":[{"type":"started","id":"response-one","model":"native-model"},
            {"type":"content_added","index":0,"kind":"reasoning"}]},
         "observation":{"transport":"http_sse","http_version":"HTTP/2","status_code":200,
            "request_id":"upstream-494",
            "client_headers":[{"name":"x-bytes","value":"/w=="},{"name":"x-bytes","value":"/g=="}],
            "provider_metadata":"{ \"future\": 1e3 }","timings":{"connect_ms":5,"headers_ms":8}}},
        {"event":{"facts":[{"type":"reasoning_delta","index":0,"text":""}]}},
        {"event":{"facts":[{"type":"reasoning_delta","index":0,"text":"thinking"}]}},
        {"event":{"facts":[{"type":"content_added","index":1,"kind":"text"},{"type":"text_delta","index":1,"text":"answer"}]}},
        {"event":{"facts":[]},"observation":{"transport":"http_sse","service_tier":"priority",
            "timings":{"upstream_response_ms":1000,"upstream_api_overhead_ms":1.25,"upstream_engine_ms":998.75}}},
        {"event":{"facts":[{"type":"usage","usage":{"input_tokens":7,"output_tokens":2}},
            {"type":"completed","id":"response-one","model":"native-model","reason":"stop"}]},
         "observation":{"transport":"http_sse","provider_metadata":"not-json","timings":{"first_token_ms":41}}}
    ]);
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let context = context(&runtime, &generation, "key-one");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut stream = execute_with_context(Account::new(), context, None);
    let mut observations = Vec::new();
    while let Some(event) = stream.next().await {
        observations.push(event.unwrap().response_observation().unwrap().clone());
    }
    assert_eq!(observations.len(), 6);
    assert_eq!(observations[0].timings().first_token_ms, None);
    assert_eq!(observations[1].timings().first_token_ms, None);
    let first_output = observations[2].timings().first_token_ms.unwrap();
    assert!(first_output >= 50, "首字计时必须包括调用前的等待");
    assert_eq!(
        observations[2].timings().first_reasoning_ms,
        Some(first_output)
    );
    assert!(observations[3].timings().first_text_ms.unwrap() >= first_output);
    assert_eq!(observations[3].timings().upstream_response_ms, None);
    let last = observations.last().unwrap();
    assert_eq!(last.timings().first_token_ms, Some(41));
    assert_eq!(last.timings().connect_ms, Some(5));
    assert_eq!(last.timings().headers_ms, Some(8));
    assert_eq!(last.timings().upstream_response_ms, Some(1000));
    assert_eq!(last.timings().upstream_api_overhead_ms, Some(1.25));
    assert_eq!(last.timings().upstream_engine_ms, Some(998.75));
    assert_eq!(last.status_code(), Some(200));
    assert_eq!(last.http_version().unwrap().as_str(), "HTTP/2");
    assert_eq!(last.request_id().unwrap().as_str(), "upstream-494");
    assert_eq!(last.service_tier(), Some("priority"));
    assert_eq!(
        last.provider_metadata().unwrap().as_json(),
        "{ \"future\": 1e3 }"
    );
    assert_eq!(last.client_headers().len(), 2);
    assert_eq!(last.client_headers()[0].value().as_ref(), [255]);
    assert_eq!(last.client_headers()[1].value().as_ref(), [254]);
    drop(stream);
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn managed_http_preserves_byte_headers_trailers_and_version_for_plugins() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for streaming in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let upstream = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                assert!(socket.read_buf(&mut request).await.unwrap() > 0);
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nX-Bytes: \xff\r\nX-Bytes: other\r\nTransfer-Encoding: chunked\r\nTrailer: x-tail\r\n\r\n").await.unwrap();
            let body = if streaming { "data: {}\n\n" } else { "{}" };
            socket
                .write_all(format!("{:x}\r\n{body}\r\n", body.len()).as_bytes())
                .await
                .unwrap();
            socket
                .write_all(b"0\r\nx-tail: \xfe\r\nx-tail: final\r\n\r\n")
                .await
                .unwrap();
        });
        let records = tempfile::tempdir().unwrap();
        let marker = records.path().join("http.jsonl");
        let mut config = configuration(&base, streaming);
        config["upstream_callbacks"][0]["body"] = json!("");
        config["upstream_http_marker"] = json!(marker);
        let (cache, _, runtime) = setup(config).await;
        let generation =
            ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
                .await
                .unwrap();
        let mut stream = execute(&runtime, &generation, Account::new(), "key-one", None);
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        upstream.await.unwrap();
        let observations: Vec<Value> = std::fs::read_to_string(&marker)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(observations[0]["http_version"], "HTTP/1.1");
        let headers = observations[0]["headers"].as_array().unwrap();
        assert!(headers.contains(&json!(["x-bytes", "/w=="])));
        assert!(headers.contains(&json!(["x-bytes", STANDARD.encode("other")])));
        let trailers = &observations.last().unwrap()["trailers"];
        assert_eq!(
            trailers,
            &json!([["x-tail", "/g=="], ["x-tail", STANDARD.encode("final")]])
        );
        drop(stream);
        drop(generation);
        runtime.shutdown().await;
        super::wait_until_empty(cache.path()).await;
    }
}

#[tokio::test]
async fn adapter_accepts_service_tier_resolved_by_the_terminal_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;
    let mut config = configuration(&server.uri(), false);
    config["upstream_events"][0]["observation"] =
        json!({"transport":"http_json","service_tier":"auto"});
    config["upstream_events"][1]["observation"] =
        json!({"transport":"http_json","service_tier":"default"});
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let mut stream = execute(&runtime, &generation, Account::new(), "key-one", None);
    let mut tiers = Vec::new();
    let mut completed = false;
    while let Some(event) = stream.next().await {
        let event = event.unwrap();
        tiers.push(
            event
                .response_observation()
                .unwrap()
                .service_tier()
                .unwrap()
                .to_owned(),
        );
        completed |= event
            .canonical_facts()
            .iter()
            .any(|fact| matches!(fact, GatewayEvent::Completed(_)));
    }
    assert_eq!(tiers, ["auto", "default"]);
    assert!(completed);
    drop(stream);
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn adapter_failure_preserves_upstream_diagnostics_and_native_feedback() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;
    let mut config = configuration(&server.uri(), false);
    let message = format!("fixture rate limit {}", "x".repeat(64 * 1024));
    config["upstream_events"] = json!([{
        "event": {"facts": []},
        "observation":{"transport":"http_json","status_code":429,"timings":{"upstream_response_ms":230}},
        "failure": {
            "kind": "rate_limited", "status": 429, "retry_after_ms": 1500,
            "message": message, "code": "rate_limit_exceeded"
        }
    }]);
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let account = Account::new();
    let mut stream = execute(&runtime, &generation, Arc::clone(&account), "key-one", None);
    let mut error = stream.next().await.unwrap().unwrap_err();
    assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
    assert_eq!(error.send_state(), UpstreamSendState::Sent);
    assert_eq!(error.upstream_status(), Some(429));
    assert!(
        error.replay_is_safe(),
        "宿主观测的单次 HTTP429 应允许 Core 判断重试"
    );
    assert_eq!(
        error.upstream_code().unwrap().as_str(),
        "rate_limit_exceeded"
    );
    assert_eq!(error.retry_after(), Some(Duration::from_millis(1500)));
    assert_eq!(
        error.client_visible_upstream_error().unwrap().message(),
        message
    );
    assert_eq!(
        error.upstream_failure_fields().unwrap().message.as_deref(),
        Some(message.as_str())
    );
    let observations = error.take_atomic_client_events();
    let observation = observations[0].response_observation().unwrap();
    assert_eq!(observation.status_code(), Some(429));
    assert_eq!(observation.timings().upstream_response_ms, Some(230));
    let snapshot = error.stable_snapshot();
    let raw: Value = serde_json::from_str(snapshot.raw_upstream_error().unwrap().as_str()).unwrap();
    assert_eq!(raw["message"], message);
    assert_eq!(raw["code"], "rate_limit_exceeded");
    assert_eq!(raw["status"], 429);
    let diagnostic = snapshot.diagnostic().unwrap();
    assert_eq!(diagnostic.code(), Some("plugin_upstream_failure"));
    assert!(!diagnostic.as_str().contains("fixture rate limit"));
    assert!(!format!("{snapshot:?}").contains("fixture rate limit"));
    assert!(generation.is_ready(), "上游 429 不能停止插件");
    assert!(generation.can_serve());
    assert_eq!(account.failures.load(Ordering::SeqCst), 1);
    drop(stream);
    assert_eq!(Arc::strong_count(&account), 1);
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn adapter_replay_requires_a_single_managed_http_rejection_before_output() {
    for scenario in [
        "json",
        "stream",
        "no_request",
        "http_200",
        "http_503",
        "wrong_status",
        "wrong_kind",
        "sequential",
        "concurrent",
        "auxiliary",
        "unmanaged",
        "started",
        "text",
        "tool",
        "failure_wire",
    ] {
        let server = MockServer::start().await;
        let status = match scenario {
            "http_200" => 200,
            "http_503" => 503,
            _ => 429,
        };
        let requests = match scenario {
            "no_request" => 0,
            "sequential" | "concurrent" => 2,
            _ => 1,
        };
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status).set_body_string("{}"))
            .expect(requests)
            .mount(&server)
            .await;
        let mut config = configuration(&server.uri(), scenario == "stream");
        let callback = config["upstream_callbacks"][0].clone();
        match scenario {
            "no_request" => config["upstream_callbacks"] = json!([]),
            "sequential" => config["upstream_callbacks"] = json!([callback, callback]),
            "concurrent" => config["upstream_callbacks"] = json!([[callback, callback]]),
            "auxiliary" => {
                config["upstream_registration"]["adapters"][0]["paths"][0]["purpose"] =
                    json!("auxiliary");
            }
            "unmanaged" => {
                config["upstream_callbacks"] = json!([{
                    "method":"host.http.do", "params":{"method":"POST","url":server.uri()},
                    "body":"request"
                }]);
            }
            _ => {}
        }
        let mut events = Vec::new();
        if matches!(scenario, "started" | "text" | "tool") {
            events.push(json!({"event":{"facts":[{"type":"started","id":"response-one"}]}}));
        }
        if matches!(scenario, "text" | "tool") {
            let kind = if scenario == "text" {
                "text"
            } else {
                "tool_call"
            };
            events
                .push(json!({"event":{"facts":[{"type":"content_added","index":0,"kind":kind}]}}));
            let fact = if scenario == "text" {
                json!({"type":"text_delta","index":0,"text":"partial"})
            } else {
                json!({"type":"tool_call_delta","index":0,"id":"call-one","name":"write_file","arguments":"{}"})
            };
            events.push(json!({"event":{"facts":[fact]}}));
        }
        let mut failure = json!({
            "event":{"facts":[]},
            "failure":{"kind":"rate_limited","status":429,"message":"fixture rejection"}
        });
        if scenario == "wrong_status" {
            failure["failure"]["status"] = json!(503);
        }
        if scenario == "wrong_kind" {
            failure["failure"]["kind"] = json!("unavailable");
        }
        if scenario == "text" {
            // 长错误仍保留分类，但已有部分输出时不能据此重放请求
            failure["failure"]["message"] = json!("x".repeat(64 * 1024 + 1));
        }
        if scenario == "failure_wire" {
            failure["wire"] = json!("http");
        }
        events.push(failure);
        config["upstream_events"] = json!(events);
        let (cache, _, runtime) = setup(config).await;
        let generation =
            ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
                .await
                .unwrap();
        let account = Account::new();
        let mut stream = execute(&runtime, &generation, Arc::clone(&account), "key-one", None);
        let error = loop {
            match stream.next().await.expect("fixture must report a failure") {
                Ok(_) => {}
                Err(error) => break error,
            }
        };
        assert_eq!(
            error.kind(),
            if scenario == "wrong_kind" {
                ProviderErrorKind::Unavailable
            } else {
                ProviderErrorKind::RateLimited
            },
            "{scenario}"
        );
        assert_eq!(
            error.replay_is_safe(),
            matches!(scenario, "json" | "stream"),
            "{scenario}"
        );
        assert_eq!(
            error.send_state(),
            if requests == 0 {
                UpstreamSendState::NotSent
            } else {
                UpstreamSendState::Sent
            },
            "{scenario}"
        );
        drop(stream);
        assert_eq!(Arc::strong_count(&account), 1, "{scenario}");
        drop(generation);
        runtime.shutdown().await;
        super::wait_until_empty(cache.path()).await;
    }
}

async fn pending_http_callback(
    directory: &tempfile::TempDir,
) -> (Value, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let marker = directory.path().join("pending-http-received");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pending_url = format!("http://{}/pending", listener.local_addr().unwrap());
    let received = marker.clone();
    let pending = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = [0; 4096];
        socket.read_exact(&mut bytes[..5]).await.unwrap();
        assert_eq!(&bytes[..5], b"POST ");
        std::fs::write(received, b"received").unwrap();
        // 不返回响应头；父调用结束必须释放尚未确定结果的 HTTP 请求
        while socket.read(&mut bytes).await.unwrap() != 0 {}
        let _ = socket.shutdown().await;
    });
    let callback = json!({
        "method":"host.upstream.http.do",
        "params":{"method":"POST","path":pending_url,"headers":[]},
        "pending_marker":marker
    });
    (callback, pending)
}

#[tokio::test]
async fn adapter_rejection_with_pending_http_revokes_the_call_without_replay() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;
    let directory = tempfile::tempdir().unwrap();
    let (callback, pending) = pending_http_callback(&directory).await;
    let mut config = configuration(&server.uri(), false);
    config["upstream_callbacks"] = json!([config["upstream_callbacks"][0], callback]);
    config["upstream_events"] = json!([{
        "event":{"facts":[]},
        "failure":{"kind":"rate_limited","status":429,"message":"fixture rejection"}
    }]);
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let account = Account::new();
    let mut stream = execute(&runtime, &generation, Arc::clone(&account), "key-one", None);
    let error = tokio::time::timeout(Duration::from_secs(10), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
    assert!(!error.replay_is_safe());
    assert_ne!(error.send_state(), UpstreamSendState::NotSent);
    tokio::time::timeout(Duration::from_secs(5), pending)
        .await
        .unwrap()
        .unwrap();
    drop(stream);
    drop(generation);
    runtime.shutdown().await;
    assert_eq!(Arc::strong_count(&account), 1);
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn adapter_overrides_auth_headers_and_rejects_stale_continuation() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(2)
        .mount(&server)
        .await;
    let (cache, _, runtime) = setup(configuration(&server.uri(), false)).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let mut stream = execute(&runtime, &generation, Account::new(), "key-one", None);
    let mut state = None;
    while let Some(event) = stream.next().await {
        state = event.unwrap().take_session_update().or(state);
    }
    drop(stream);
    for (key, account) in [
        ("key-two", Account::new()),
        ("key-one", Account::with_identity("acct_other", 1)),
        ("key-one", Account::with_identity("acct_one", 2)),
    ] {
        let error = execute(&runtime, &generation, account, key, state.clone())
            .next()
            .await
            .unwrap()
            .err()
            .unwrap();
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    }
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;

    let mut config = configuration(&server.uri(), false);
    config["upstream_callbacks"][0]["params"]["headers"] =
        json!([["Authorization", STANDARD.encode("injected")]]);
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let mut stream = execute(&runtime, &generation, Account::new(), "key-one", None);
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    drop(stream);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].headers.get("authorization").unwrap(),
        "injected"
    );
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn adapter_does_not_publish_completed_when_rpc_fails_after_terminal_frame() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    let mut config = configuration(&server.uri(), false);
    config["upstream_tail_error"] = json!(true);
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let mut stream = execute(&runtime, &generation, Account::new(), "key-one", None);
    stream.next().await.unwrap().unwrap();
    let error = stream.next().await.unwrap().err().unwrap();
    assert_eq!(error.kind(), ProviderErrorKind::Unavailable);
    assert_eq!(error.send_state(), UpstreamSendState::Sent);
    let mut error = error;
    let raw: Value = serde_json::from_str(error.raw_upstream_error().unwrap().as_str()).unwrap();
    assert_eq!(raw["source"], "plugin_upstream_adapter");
    assert_eq!(raw["fault"]["message"], "fixture terminal fault");
    assert_eq!(error.diagnostic().unwrap().stage(), Some("plugin_rpc"));
    assert!(
        !error
            .diagnostic()
            .unwrap()
            .as_str()
            .contains("fixture terminal fault")
    );
    assert!(!format!("{error:?}").contains("fixture terminal fault"));
    let atomic = error.take_atomic_client_events();
    assert!(
        atomic
            .iter()
            .any(|event| event.response_observation().is_some())
    );
    let facts = atomic
        .into_iter()
        .flat_map(|event| event.into_parts().0)
        .collect::<Vec<_>>();
    assert_eq!(facts.len(), 2);
    assert!(matches!(facts[0], GatewayEvent::Usage(_)));
    assert!(matches!(facts[1], GatewayEvent::CalculatedCost(_)));
    drop(stream);
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn overlapping_adapter_declarations_keep_first_match_without_blocking_preparation() {
    for scoped in [false, true] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/adapter/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = configuration(&server.uri(), false);
        if scoped {
            config["upstream_registration"]["adapters"][0]["account_ids"] = json!(["acct_one"]);
        }
        let mut duplicate = config["upstream_registration"]["adapters"][0].clone();
        duplicate["base_url"] = json!("https://unused.invalid/adapter/");
        config["upstream_registration"]["adapters"]
            .as_array_mut()
            .unwrap()
            .push(duplicate);
        let (cache, _, runtime) = setup(config).await;
        let generation =
            ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
                .await
                .unwrap();
        let mut stream = execute(&runtime, &generation, Account::new(), "key-one", None);
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        drop(stream);
        drop(generation);
        runtime.shutdown().await;
        super::wait_until_empty(cache.path()).await;
    }
}

#[tokio::test]
async fn adapter_registration_preserves_plugin_targets_with_typed_provider_decoding() {
    for target in [
        "../responses",
        "https://elsewhere.invalid/responses",
        "responses?other=1",
        "%2e%2e/responses",
        "/responses",
    ] {
        let mut config = configuration("https://example.invalid", false);
        config["upstream_registration"]["adapters"][0]["paths"][0]["path"] = json!(target);
        let (_, store, runtime) = setup(config).await;
        let snapshot = store.snapshot.lock().unwrap().clone();
        assert!(
            gateway_admin::ports::plugins::PluginPreparation::prepare(&runtime, snapshot)
                .await
                .is_ok()
        );
        runtime.shutdown().await;
    }
    let mut config = configuration("https://example.invalid", false);
    config["upstream_registration"]["adapters"][0]["provider"] = json!("custom");
    let (_, store, runtime) = setup(config).await;
    let snapshot = store.snapshot.lock().unwrap().clone();
    assert!(
        gateway_admin::ports::plugins::PluginPreparation::prepare(&runtime, snapshot)
            .await
            .is_err()
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn adapter_registration_requires_explicit_account_scope() {
    let mut config = configuration("https://example.invalid", false);
    config["upstream_registration"]["adapters"][0]
        .as_object_mut()
        .unwrap()
        .remove("account_ids");
    let (cache, store, runtime) = setup(config).await;
    let snapshot = store.snapshot.lock().unwrap().clone();
    assert!(
        gateway_admin::ports::plugins::PluginPreparation::prepare(&runtime, snapshot)
            .await
            .is_err()
    );
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn account_scoped_adapter_rechecks_the_invocation_account_before_sending() {
    let server = MockServer::start().await;
    let mut config = configuration(&server.uri(), false);
    config["upstream_registration"]["adapters"][0]["account_ids"] = json!(["acct_one"]);
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let context = context(&runtime, &generation, "key-one");
    let provider = ProviderKind::new("openai").unwrap();
    let model = UpstreamModelId::new("native-model").unwrap();
    let adapter = context
        .upstream_adapter_for_account(
            &provider,
            &model,
            &ProviderAccountId::new("acct_one").unwrap(),
        )
        .unwrap()
        .unwrap();
    let account = Account::with_identity("acct_other", 1);
    let metadata = ProviderCallMetadata::new(
        provider,
        model,
        account.id.clone(),
        UpstreamTransport::new(adapter.transport()).unwrap(),
    );
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            json!({"model":"native-model","input":"hello"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap(),
    ));
    let mut stream = adapter.execute(UpstreamAdapterInvocation {
        operation,
        headers: vec![],
        context,
        metadata,
        account: account.clone(),
    });
    let error = stream.next().await.unwrap().unwrap_err();
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert_eq!(account.failures.load(Ordering::SeqCst), 1);
    assert!(server.received_requests().await.unwrap().is_empty());
    drop(stream);
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

async fn websocket_continuation(mut stream: EventStream) -> ProviderSessionState {
    let mut state = None;
    while let Some(event) = stream.next().await {
        state = event.unwrap().take_session_update().or(state);
    }
    let state = state.unwrap();
    assert!(state.extension_owner().unwrap().connection_local);
    state
}

async fn assert_websocket_rejected(
    runtime: &gateway_plugin_runtime::PluginRuntime,
    generation: &ExtensionSetReference,
    key: &str,
    state: ProviderSessionState,
) {
    let mut stream = execute(runtime, generation, Account::new(), key, Some(state));
    let error = stream.next().await.unwrap().unwrap_err();
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
}

#[tokio::test]
async fn websocket_adapter_round_trips_large_messages_at_the_frozen_budget() {
    use futures::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = websocket_configuration(&format!("http://{}", listener.local_addr().unwrap()));
    // 读取整条上游消息后只交付业务事实，业务事件仍使用独立的编码预算
    config["upstream_callbacks"][2]["expect_request_body"] = json!(true);
    config["upstream_callbacks"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "method":"host.upstream.websocket.read","params":{},"expected_payload_bytes":2
        }));
    config["upstream_events"][1]["wire"] = Value::Null;
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let operation = generate_operation(json!("x".repeat(8 * 1024 * 1024)));
    let expected = operation.middleware_body().unwrap();
    let context = context_with_body_limit(
        &runtime,
        &generation,
        "key-one",
        Default::default(),
        expected.len(),
    );
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let Message::Text(request) = ws.next().await.unwrap().unwrap() else {
            panic!("应收到完整的文本请求")
        };
        assert!(request.as_bytes() == expected.as_ref());
        ws.send(Message::Binary(request.into())).await.unwrap();
        // 插件取完大消息时，末条消息与关闭帧可能已经到达
        ws.send(Message::Text("{}".into())).await.unwrap();
        ws.close(None).await.unwrap();
    });
    websocket_continuation(execute_operation(Account::new(), context, operation, None)).await;
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn websocket_adapter_rejects_oversized_send_before_writing_and_keeps_handshake_state() {
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = websocket_configuration(&format!("http://{}", listener.local_addr().unwrap()));
    config["upstream_callbacks"][1]["params"]["kind"] = json!("binary");
    config["upstream_callbacks"][1]["body"] = json!("x".repeat(257));
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        assert!(matches!(
            ws.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));
    });
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let context =
        context_with_body_limit(&runtime, &generation, "key-one", Default::default(), 256);
    let mut stream = execute_with_context(Account::new(), context, None);
    let error = stream.next().await.unwrap().unwrap_err();
    let raw: Value = serde_json::from_str(error.raw_upstream_error().unwrap().as_str()).unwrap();
    let fault = &raw["fault"];
    assert_eq!(fault["code"], "invalid_input");
    assert_eq!(fault["send_state"], "not_sent");
    assert_eq!(fault["details"]["reason"], "websocket_message_too_large");
    assert_eq!(fault["details"]["actual_bytes"], 257);
    assert_eq!(fault["details"]["limit_bytes"], 256);
    assert_eq!(error.send_state(), UpstreamSendState::Sent);
    drop(stream);
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn websocket_adapter_reports_receive_capacity_after_sending_request() {
    use tokio::io::AsyncWriteExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = websocket_configuration(&format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        assert!(matches!(ws.next().await, Some(Ok(Message::Text(_)))));
        // 单帧长度已超限，仅读帧头就应报错，无需实际分配和写入全部载荷
        let mut header = vec![0x82, 127];
        header.extend((16 * 1024 * 1024 + 1_u64).to_be_bytes());
        ws.get_mut().write_all(&header).await.unwrap();
        assert!(matches!(
            ws.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));
    });
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let mut stream = execute(&runtime, &generation, Account::new(), "key-one", None);
    let error = stream.next().await.unwrap().unwrap_err();
    let raw: Value = serde_json::from_str(error.raw_upstream_error().unwrap().as_str()).unwrap();
    assert_eq!(raw["fault"]["code"], "capacity");
    assert_eq!(raw["fault"]["send_state"], "sent");
    let details = &raw["fault"]["details"];
    assert_eq!(details["reason"], "websocket_frame_too_large");
    assert_eq!(details["actual_bytes"], 16 * 1024 * 1024 + 1);
    assert_eq!(details["limit_bytes"], 16 * 1024 * 1024);
    assert_eq!(error.send_state(), UpstreamSendState::Sent);
    drop(stream);
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn websocket_continuation_reuses_exact_connection_and_consumes_each_handle_once() {
    use futures::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_hdr_async(
            socket,
            |request: &tokio_tungstenite::tungstenite::handshake::server::Request, mut response: tokio_tungstenite::tungstenite::handshake::server::Response| {
                assert_eq!(
                    request.headers()["authorization"],
                    "Bearer fixture-native-token"
                );
                response.headers_mut().append("x-bytes", http::HeaderValue::from_static("handshake-value"));
                Ok(response)
            },
        )
        .await
        .unwrap();
        for _ in 0..2 {
            assert!(matches!(
                ws.next().await.unwrap().unwrap(),
                Message::Text(_)
            ));
            ws.send(Message::Text("{}".into())).await.unwrap();
        }
        assert!(ws.next().await.is_none_or(|result| result.is_err()));
    });
    let records = tempfile::tempdir().unwrap();
    let marker = records.path().join("handshake.jsonl");
    let mut config = websocket_configuration(&base);
    config["upstream_http_marker"] = json!(marker);
    // 原连接按新一轮预算拒绝超限消息，随后仍能发送合法消息
    let mut resumed = config["upstream_callbacks"].as_array().unwrap().clone();
    resumed.insert(1, json!({
        "method":"host.upstream.websocket.send","params":{"kind":"text"},"body":"x".repeat(257),
        "expected_error":{"code":"invalid_input","send_state":"not_sent","reason":"websocket_message_too_large"}
    }));
    config["upstream_continuation_callbacks"] = Value::Array(resumed);
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let first = execute(&runtime, &generation, Account::new(), "key-one", None);
    let state = websocket_continuation(first).await;
    assert_websocket_rejected(&runtime, &generation, "key-two", state.clone()).await;
    let context =
        context_with_body_limit(&runtime, &generation, "key-one", Default::default(), 256);
    let mut second = execute_with_context(Account::new(), context, Some(state.clone()));
    while let Some(event) = second.next().await {
        event.unwrap();
    }
    drop(second);
    let handshakes: Vec<Value> = std::fs::read_to_string(&marker)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|value| value["status"] == 101)
        .collect();
    assert_eq!(handshakes.len(), 2);
    assert_eq!(handshakes[0], handshakes[1]);
    assert_eq!(handshakes[0]["http_version"], "HTTP/1.1");
    assert!(
        handshakes[0]["headers"]
            .as_array()
            .unwrap()
            .contains(&json!(["x-bytes", STANDARD.encode("handshake-value")]))
    );

    assert_websocket_rejected(&runtime, &generation, "key-one", state).await;
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

async fn idle_websocket(
    runtime: &gateway_plugin_runtime::PluginRuntime,
    generation: &ExtensionSetReference,
    listener: &tokio::net::TcpListener,
) -> (
    ProviderSessionState,
    tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
) {
    use futures::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let server = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let request = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&request).unwrap()["input"],
            "hello"
        );
        ws.send(Message::Text("{}".into())).await.unwrap();
        ws
    };
    let first = execute(runtime, generation, Account::new(), "key-one", None);
    tokio::join!(websocket_continuation(first), server)
}

async fn disconnect_idle_websocket(
    runtime: &gateway_plugin_runtime::PluginRuntime,
    generation: &ExtensionSetReference,
    listener: &tokio::net::TcpListener,
) -> ProviderSessionState {
    use tokio_tungstenite::tungstenite::Message;

    let (state, mut ws) = idle_websocket(runtime, generation, listener).await;
    // 第一轮已归还连接后才发 Close，等待宿主确认或断流，避免依赖固定睡眠
    ws.close(None).await.unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap();
    assert!(matches!(
        closed,
        None | Some(Err(_) | Ok(Message::Close(_)))
    ));
    state
}

#[tokio::test]
async fn websocket_heartbeat_does_not_renew_the_idle_continuation() {
    use futures::SinkExt as _;
    use tokio::time::{advance, pause, resume, timeout};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = websocket_configuration(&format!("http://{}", listener.local_addr().unwrap()));
    let records = tempfile::tempdir().unwrap();
    let marker = records.path().join("executions.jsonl");
    config["upstream_marker"] = json!(marker);
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let (state, mut ws) = idle_websocket(&runtime, &generation, &listener).await;
    // 只推进空闲计时，真实网络交互期间恢复时钟，避免自动快进到 Pong 超时
    pause();
    advance(Duration::from_secs(30 * 60 - 5)).await;
    resume();
    let wait = Duration::from_secs(3);
    assert!(matches!(
        timeout(wait, ws.next()).await.unwrap(),
        Some(Ok(Message::Ping(_)))
    ));
    // 库会先刷出匹配的 Pong，等待回包以确认宿主处理完心跳
    ws.send(Message::Ping(vec![42].into())).await.unwrap();
    assert!(
        matches!(timeout(wait, ws.next()).await.unwrap(), Some(Ok(Message::Pong(data))) if data.as_ref() == [42])
    );
    pause();
    advance(Duration::from_secs(6)).await;
    resume();
    assert!(matches!(
        timeout(wait, ws.next()).await.unwrap(),
        None | Some(Err(_) | Ok(Message::Close(_)))
    ));
    assert_websocket_rejected(&runtime, &generation, "key-one", state).await;
    assert_eq!(std::fs::read_to_string(marker).unwrap().lines().count(), 1);
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn websocket_idle_disconnect_keeps_pending_http_send_ambiguous() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = websocket_configuration(&format!("http://{}", listener.local_addr().unwrap()));
    let directory = tempfile::tempdir().unwrap();
    let (callback, pending) = pending_http_callback(&directory).await;
    config["upstream_continuation_callbacks"] = json!([callback, config["upstream_callbacks"][0]]);
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let state = disconnect_idle_websocket(&runtime, &generation, &listener).await;
    let mut stream = execute(
        &runtime,
        &generation,
        Account::new(),
        "key-one",
        Some(state),
    );
    let error = tokio::time::timeout(Duration::from_secs(10), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    let raw: Value = serde_json::from_str(error.raw_upstream_error().unwrap().as_str()).unwrap();
    let fault = &raw["fault"];
    assert_eq!(fault["code"], "rejected");
    assert_eq!(
        fault["details"]["reason"],
        "continuation_connection_unavailable"
    );
    assert_eq!(fault["send_state"], "ambiguous");
    assert_eq!(error.send_state(), UpstreamSendState::Ambiguous);
    assert!(!error.replay_is_safe());
    tokio::time::timeout(Duration::from_secs(5), pending)
        .await
        .unwrap()
        .unwrap();
    drop(stream);
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn websocket_idle_disconnect_requires_explicit_abandonment_before_full_recovery() {
    use futures::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let records = tempfile::tempdir().unwrap();
    let marker = records.path().join("recovery.jsonl");
    let mut config = websocket_configuration(&format!("http://{}", listener.local_addr().unwrap()));
    config["upstream_marker"] = json!(marker);
    let mut stale_open = config["upstream_callbacks"][0].clone();
    stale_open["expected_error"] = json!({
        "code":"rejected","send_state":"not_sent","reason":"continuation_connection_unavailable"
    });
    config["upstream_continuation_callbacks"] = json!([
        stale_open,
        {"method":"host.upstream.websocket.send","params":{"kind":"text"},"body":"delta","expected_error":stale_open["expected_error"]},
        stale_open,
        {"method":"host.upstream.websocket.close","params":{}},
        config["upstream_callbacks"][0],
        config["upstream_callbacks"][1],
        config["upstream_callbacks"][2]
    ]);
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let state = disconnect_idle_websocket(&runtime, &generation, &listener).await;
    assert_websocket_rejected(&runtime, &generation, "key-two", state.clone()).await;

    let full = generate_operation(json!([
        {"role":"user","content":"hello"},
        {"role":"assistant","content":"hello!"},
        {"role":"user","content":"continue"}
    ]));
    let expected = full.middleware_body().unwrap();
    let second = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let request = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert_eq!(request.as_bytes(), expected.as_ref());
        ws.send(Message::Text("{}".into())).await.unwrap();
        assert!(ws.next().await.is_none_or(|result| result.is_err()));
    });
    websocket_continuation(execute_operation(
        Account::new(),
        context(&runtime, &generation, "key-one"),
        full,
        Some(state.clone()),
    ))
    .await;
    assert_websocket_rejected(&runtime, &generation, "key-one", state).await;

    // 错误归属和重复使用都必须在进入插件前被拒绝
    let records = std::fs::read_to_string(marker).unwrap();
    let mut calls = records
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap());
    assert!(calls.next().unwrap()["continuation"].is_null());
    let resumed = calls.next().unwrap();
    assert_eq!(resumed["key"], "key-one");
    assert_eq!(resumed["continuation"]["scope"], "connection_local");
    assert!(calls.next().is_none());
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
    tokio::time::timeout(Duration::from_secs(2), second)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn websocket_adapter_can_send_while_a_read_callback_is_pending() {
    use futures::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        assert_eq!(
            socket.next().await.unwrap().unwrap(),
            Message::Text("control".into())
        );
        let payload = format!("{{}}{}", " ".repeat(1024 * 1024));
        socket.send(Message::Text(payload.into())).await.unwrap();
        assert!(socket.next().await.is_none_or(|result| result.is_err()));
    });
    let mut config = configuration(&base, false);
    config["upstream_registration"]["adapters"][0]["transport"] = json!("websocket");
    config["upstream_events"][1]["continuation"]["scope"] = json!("connection_local");
    config["upstream_callbacks"] = json!([
        {"method":"host.upstream.websocket.open","params":{"path":"responses","headers":[]}},
        [
            {"method":"host.upstream.websocket.read","params":{}, "expected_payload_bytes":1024 * 1024 + 2},
            {"method":"host.upstream.websocket.send","params":{"kind":"text"},"body":"control"}
        ]
    ]);
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let mut stream = execute(&runtime, &generation, Account::new(), "key-one", None);
    let mut continuation = None;
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(event) = stream.next().await {
            continuation = event.unwrap().take_session_update().or(continuation.take());
        }
    })
    .await
    .unwrap();
    assert!(
        continuation
            .unwrap()
            .extension_owner()
            .unwrap()
            .connection_local
    );
    drop(stream);
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn cancelling_adapter_body_closes_pending_websocket_and_releases_selected_account() {
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (sent, received) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        assert!(matches!(
            socket.next().await.unwrap().unwrap(),
            Message::Text(_)
        ));
        sent.send(()).unwrap();
        assert!(socket.next().await.is_none_or(|result| result.is_err()));
    });
    let mut config = configuration(&base, false);
    config["upstream_registration"]["adapters"][0]["transport"] = json!("websocket");
    config["upstream_callbacks"] = json!([
        {"method":"host.upstream.websocket.open","params":{"path":"responses","headers":[]}},
        {"method":"host.upstream.websocket.send","params":{"kind":"text"},"body":"request"},
        {"method":"host.upstream.websocket.read","params":{}}
    ]);
    let (cache, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let account = Account::new();
    let mut stream = execute(&runtime, &generation, account.clone(), "key-one", None);
    let mut reading = Box::pin(stream.next());
    tokio::select! {
        result = &mut reading => panic!("上游等待期间不应提前产生结果：{}", result.is_some()),
        result = tokio::time::timeout(Duration::from_secs(3), received) => result.unwrap().unwrap(),
    }
    drop(reading);
    drop(stream);
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while Arc::strong_count(&account) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(generation);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn upstream_adapter_usage_uses_native_account_pricing() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&server)
        .await;
    let mut config = configuration(&server.uri(), false);
    config["upstream_events"][0]["event"]["facts"][0]["model"] = Value::Null;
    config["upstream_events"][1]["event"]["facts"][1]["model"] = Value::Null;
    let (_, _, runtime) = setup(config).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let mut stream = execute(&runtime, &generation, Account::new(), "key-one", None);
    let mut costs = 0;
    while let Some(event) = stream.next().await {
        costs += event
            .unwrap()
            .canonical_facts()
            .iter()
            .filter(|fact| matches!(fact, GatewayEvent::CalculatedCost(_)))
            .count();
    }
    assert_eq!(costs, 1);
    drop(stream);
    drop(generation);
    runtime.shutdown().await;
}

struct RotatingAdapterProvider {
    accounts: Vec<Arc<Account>>,
    selected: std::sync::Mutex<Vec<ProviderAccountId>>,
}

#[async_trait::async_trait]
impl gateway_core::engine::provider::Provider for RotatingAdapterProvider {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn catalog_generation(&self) -> gateway_core::routing::ProviderCatalogGeneration {
        Default::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<gateway_core::routing::ProviderModelCapabilities>, ProviderError> {
        Ok(vec![gateway_core::routing::ProviderModelCapabilities::new(
            UpstreamModelId::new("native-model").unwrap(),
            gateway_core::routing::ModelCapabilities::new(
                std::collections::BTreeSet::from([
                    gateway_core::operation::OperationKind::Generate,
                ]),
                None,
            ),
        )])
    }

    async fn execute(
        self: Arc<Self>,
        request: gateway_core::engine::provider::ProviderRequest,
        context: AttemptContext,
    ) -> Result<gateway_core::engine::provider::ProviderStream, ProviderError> {
        let account = self
            .accounts
            .iter()
            .find(|account| !context.excluded_accounts().contains(&account.id))
            .cloned()
            .ok_or_else(|| {
                ProviderError::new(
                    ProviderErrorKind::NoEligibleAccount,
                    UpstreamSendState::NotSent,
                )
            })?;
        self.selected.lock().unwrap().push(account.id.clone());
        let candidate = request.candidate();
        let model = candidate.upstream_model().unwrap();
        let adapter = context
            .upstream_adapter_for_account(candidate.provider(), model, &account.id)?
            .unwrap();
        let metadata = ProviderCallMetadata::new(
            candidate.provider().clone(),
            model.clone(),
            account.id.clone(),
            UpstreamTransport::new(adapter.transport()).unwrap(),
        );
        let events = adapter.execute(UpstreamAdapterInvocation {
            operation: request.operation().clone(),
            headers: vec![],
            context,
            metadata: metadata.clone(),
            account,
        });
        Ok(gateway_core::engine::provider::ProviderStream::new(
            metadata,
            events,
            (),
        ))
    }
}

#[tokio::test]
async fn core_rotates_after_a_managed_adapter_http_rejection() {
    use gateway_core::engine::{
        execution::{ClientTransport, ExecutionRequestMetadata, StartExecution},
        provider::{Provider, ProviderRegistry},
    };
    let Some(environment) = crate::support::environment::Environment::create().await else {
        eprintln!("SKIP: plugin integration environment absent");
        return;
    };
    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let status = if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                429
            } else {
                200
            };
            ResponseTemplate::new(status).set_body_string("{}")
        })
        .expect(2)
        .mount(&server)
        .await;
    let first = environment.account(None).await;
    let second = environment.account(None).await;
    let provider = Arc::new(RotatingAdapterProvider {
        accounts: vec![
            Account::with_identity(first.as_str(), 1),
            Account::with_identity(second.as_str(), 1),
        ],
        selected: Default::default(),
    });
    let mut config = configuration(&server.uri(), false);
    config["upstream_registration"]["adapters"][0]["account_ids"] =
        json!([first.as_str(), second.as_str()]);
    config["upstream_account_events"] = json!({first.as_str(): [{
        "event":{"facts":[]},
        "failure":{"kind":"rate_limited","status":429,"message":"fixture rejection"}
    }]});
    environment.install_plugin(config).await;
    let key = "sk-adapter-rotation-fixture";
    environment.client_key("key_adapter_rotation", key).await;
    let (runtime, core) = environment
        .runtime_with_providers(
            Default::default(),
            ProviderRegistry::new([provider.clone() as Arc<dyn Provider>]).unwrap(),
        )
        .await;
    let execution = core.execution_service();
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            json!({"model":"native-model","input":"hello"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap(),
    ));
    let mut started = execution
        .start(StartExecution {
            client: execution.authenticate(key).unwrap(),
            public_model: gateway_core::routing::PublicModelId::new("native-model").unwrap(),
            operation,
            metadata: ExecutionRequestMetadata {
                protocol: "openai".into(),
                endpoint: "/v1/responses".into(),
                transport: ClientTransport::HttpJson,
                stream: false,
                client_ip: None,
                user_agent: None,
                previous_response_id: None,
            },
        })
        .await
        .unwrap();
    started.session.collect_uncommitted().await.unwrap();
    started.session.commit_downstream(Some(200)).await.unwrap();
    started.session.detach_finalize().await;
    assert_eq!(*provider.selected.lock().unwrap(), vec![first, second]);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    environment.release_plugin_accounts(&runtime);
    drop(execution);
    drop(core);
    runtime.shutdown().await;
    environment.close().await;
}

#[tokio::test]
async fn core_published_adapter_uses_normal_attempt_usage_and_cost_ledger() {
    use crate::support::environment::Environment;
    for scoped in [false, true] {
        let Some(mut environment) = Environment::create_command().await else {
            eprintln!("SKIP: plugin integration environment absent");
            return;
        };
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("authorization", "Bearer fixture-native-token"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        let account = environment.account(None).await;
        let group = environment.account_group_with_account(&account).await;
        let key_id = "key_adapter_ledger";
        environment
            .client_key_with_limits_and_groups(
                key_id,
                "sk-adapter-ledger-fixture",
                gateway_core::policy::RateLimits::unlimited(),
                vec![group],
            )
            .await;
        let mut adapter_config = configuration(&server.uri(), false);
        if scoped {
            adapter_config["upstream_registration"]["adapters"][0]["account_ids"] =
                json!([account.as_str()]);
        }
        environment.install_plugin(adapter_config).await;
        environment.install_plugin(json!({
            "plugin_id":"test.adapter-ledger-caller",
            "command_registration":{"commands":[{"name":"run","description":"执行模型"}]},
            "command_nested_model_fixture":{
                "request":{"client_key_id":key_id,"model":crate::support::native::MODEL,"protocol":"openai","operation":"generate","provider":"openai","account_id":account.as_str()},
                "body":{"model":crate::support::native::MODEL,"input":"adapter ledger"}
            },
            "command_result":{"stdout":"ok","stderr":"","exit_code":0}
        })).await;
        let (runtime, core) = environment.command_plane().await;
        let snapshot = environment
            .store
            .admin_ports()
            .plugins()
            .load_instances()
            .await
            .unwrap();
        let caller = snapshot
            .instances
            .iter()
            .find(|instance| instance.configuration.get("command_registration").is_some())
            .unwrap();
        let commands = runtime.prepare_command_line().await.unwrap();
        environment.store.start_command_line_writes().unwrap();
        let result = commands.execute(&caller.id, "run", &[]).await.unwrap();
        assert_eq!(result.stdout, "ok");
        commands.shutdown().await;
        environment
            .store
            .shutdown_command_line_writes()
            .await
            .unwrap();
        environment
            .assert_upstream_accounting(key_id, account.as_str())
            .await;
        drop(core);
        drop(runtime);
        environment.close().await;
    }
}

#[tokio::test]
async fn adapter_reconfiguration_disable_and_rollback_keep_inflight_generation_and_reap_workers() {
    for scoped in [false, true] {
        let scoped_configuration = |base: &str| {
            let mut config = configuration(base, false);
            if scoped {
                config["upstream_registration"]["adapters"][0]["account_ids"] = json!(["acct_one"]);
            }
            config
        };
        let original = MockServer::start().await;
        let replacement = MockServer::start().await;
        for (server, expected) in [(&original, 2), (&replacement, 1)] {
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
                .expect(expected)
                .mount(server)
                .await;
        }
        let (cache, store, runtime) = setup(scoped_configuration(&original.uri())).await;
        let old = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
            .await
            .unwrap();
        let account = Account::new();
        let mut old_stream = execute(&runtime, &old, account.clone(), "key-one", None);
        old_stream.next().await.unwrap().unwrap();
        {
            let mut snapshot = store.snapshot.lock().unwrap();
            snapshot.config_revision = gateway_admin::model::Revision::new(2).unwrap();
            snapshot.instances[0].revision = snapshot.config_revision;
            snapshot.instances[0].configuration = scoped_configuration(&replacement.uri());
        }
        let new = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(2).unwrap())
            .await
            .unwrap();
        assert_ne!(old.id(), new.id());
        let mut new_stream = execute(&runtime, &new, account.clone(), "key-one", None);
        new_stream.next().await.unwrap().unwrap();
        drop(old);
        let old_state = old_stream
            .next()
            .await
            .unwrap()
            .unwrap()
            .take_session_update()
            .unwrap();
        assert!(old_stream.next().await.is_none());
        drop(old_stream);
        {
            let mut snapshot = store.snapshot.lock().unwrap();
            snapshot.config_revision = gateway_admin::model::Revision::new(3).unwrap();
            snapshot.instances[0].revision = snapshot.config_revision;
            snapshot.instances[0].enabled = false;
        }
        let disabled = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(3).unwrap())
            .await
            .unwrap();
        assert!(matches!(
            context(&runtime, &disabled, "key-one")
                .upstream_adapter(
                    &ProviderKind::new("openai").unwrap(),
                    &UpstreamModelId::new("native-model").unwrap()
                )
                .unwrap(),
            UpstreamAdapterSelection::Native
        ));
        drop(new);
        assert!(
            new_stream
                .next()
                .await
                .unwrap()
                .unwrap()
                .canonical_facts()
                .iter()
                .any(|fact| matches!(fact, GatewayEvent::Completed(_)))
        );
        assert!(new_stream.next().await.is_none());
        drop(new_stream);
        drop(disabled);
        super::wait_until_empty(cache.path()).await;
        assert_eq!(Arc::strong_count(&account), 1);
        {
            let mut snapshot = store.snapshot.lock().unwrap();
            snapshot.config_revision = gateway_admin::model::Revision::new(4).unwrap();
            snapshot.instances[0].revision = snapshot.config_revision;
            snapshot.instances[0].enabled = true;
            snapshot.instances[0].configuration = scoped_configuration(&original.uri());
        }
        let restored = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(4).unwrap())
            .await
            .unwrap();
        // 恢复同一配置仍是新代次，不能复活旧进程中的续接身份
        let error = execute(
            &runtime,
            &restored,
            account.clone(),
            "key-one",
            Some(old_state),
        )
        .next()
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        let mut fresh = execute(&runtime, &restored, account.clone(), "key-one", None);
        while let Some(event) = fresh.next().await {
            event.unwrap();
        }
        drop(fresh);
        drop(restored);
        runtime.shutdown().await;
        super::wait_until_empty(cache.path()).await;
        assert_eq!(Arc::strong_count(&account), 1);
    }
}

#[tokio::test]
async fn upstream_adapter_can_dispatch_http_after_its_instance_entered_the_scope() {
    struct Http(Arc<AtomicUsize>);
    impl gateway_core::engine::middleware::http::Dispatcher for Http {
        fn dispatch(
            &self,
            context: gateway_core::engine::middleware::http::Context,
            request: gateway_core::engine::middleware::http::Request,
        ) -> BoxFuture<
            'static,
            Result<
                gateway_core::engine::middleware::http::Response,
                gateway_core::engine::middleware::MiddlewareError,
            >,
        > {
            assert!(
                context
                    .extensions
                    .contains(context.plugin_instance_id.as_deref().unwrap())
            );
            assert_eq!(context.extensions.len(), 1);
            assert_eq!(request.uri(), "/api/admin/settings");
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(gateway_core::engine::middleware::http::Response::new(
                    gateway_core::engine::middleware::http::empty_body(),
                ))
            })
        }
    }
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{\"id\":\"response-one\"}"))
        .mount(&server)
        .await;
    let mut config = configuration(&server.uri(), false);
    config["upstream_callbacks"].as_array_mut().unwrap().insert(0, json!({
        "method":"host.http.dispatch", "params": {"settings":null,"method":"GET", "uri":"/api/admin/settings", "version":"HTTP/1.1", "headers":[], "timeout_ms":null, "body":{"kind":"empty"}}
    }));
    let (_cache, _, runtime) = setup(config).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let dispatcher: Arc<dyn gateway_core::engine::middleware::http::Dispatcher> =
        Arc::new(Http(calls.clone()));
    runtime.bind_http(&dispatcher).unwrap();
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let mut stream = execute(&runtime, &generation, Account::new(), "key-one", None);
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    drop(stream);
    drop(generation);
    drop(dispatcher);
    runtime.shutdown().await;
}

#[tokio::test]
async fn malformed_adapter_events_fail_only_the_current_stream() {
    use gateway_admin::ports::plugins::PluginRuntimeDiagnostics as _;
    use std::error::Error as _;
    for (fact, has_sequence_error) in [
        (
            json!({"type":"completed","id":"never-started","model":"native-model","reason":"stop"}),
            false,
        ),
        (
            json!({"type":"text_delta","index":0,"text":"delta before start"}),
            true,
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&server)
            .await;
        let mut config = configuration(&server.uri(), false);
        config["upstream_events"] = json!([{"event":{"facts":[fact]}}]);
        let (cache, store, runtime) = setup(config).await;
        let generation =
            ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
                .await
                .unwrap();
        let mut stream = execute(&runtime, &generation, Account::new(), "key-one", None);
        let error = stream.next().await.unwrap().unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Protocol);
        if has_sequence_error {
            assert!(
                error
                    .source()
                    .unwrap()
                    .is::<gateway_core::event::EventSequenceError>()
            );
        }
        assert_eq!(error.diagnostic().unwrap().code(), Some("invalid_event"));
        assert!(generation.is_ready());
        assert!(generation.can_serve());
        let snapshot = store.snapshot.lock().unwrap().clone();
        assert!(snapshot.instances[0].enabled);
        let diagnostics = runtime
            .runtime_diagnostics(&snapshot, Some(1), Some(&generation))
            .await
            .unwrap();
        assert!(diagnostics["instance-one"].failure.is_none());
        drop(stream);
        drop(generation);
        runtime.shutdown().await;
        super::wait_until_empty(cache.path()).await;
    }
}

#[tokio::test]
async fn large_adapter_requests_use_the_frozen_budget_for_both_http_capabilities() {
    for streaming in [false, true] {
        for upstream in [false, true] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_string(if streaming {
                    "data: {}\n\n"
                } else {
                    "{}"
                }))
                .expect(if upstream { 2 } else { 4 })
                .mount(&server)
                .await;
            let mut config = configuration(&server.uri(), streaming);
            if !upstream {
                let mut inference = config["upstream_callbacks"][0].clone();
                inference["body"] = json!("{}");
                config["upstream_callbacks"]
                    .as_array_mut()
                    .unwrap()
                    .push(inference);
                config["upstream_callbacks"][0]["method"] = json!(if streaming {
                    "host.http.do_stream"
                } else {
                    "host.http.do"
                });
                config["upstream_callbacks"][0]["params"] = json!({"method":"POST", "url":format!("{}/auxiliary", server.uri()), "headers":[]});
            }
            let (cache, _, runtime) = setup(config).await;
            let generation =
                ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
                    .await
                    .unwrap();
            let account = Account::new();
            let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object(
                    "openai",
                    json!({"model":"native-model","input":"x".repeat(17 * 1024 * 1024)})
                        .as_object()
                        .unwrap()
                        .clone(),
                )
                .unwrap(),
            ));
            let expected = operation.middleware_body().unwrap();
            for accepted in [true, false, true] {
                let context = context_with_body_limit(
                    &runtime,
                    &generation,
                    "key-one",
                    Default::default(),
                    expected.len() - usize::from(!accepted),
                );
                let provider = ProviderKind::new("openai").unwrap();
                let model = UpstreamModelId::new("native-model").unwrap();
                let adapter = context
                    .upstream_adapter_for_account(&provider, &model, &account.id)
                    .unwrap()
                    .unwrap();
                let metadata = ProviderCallMetadata::new(
                    provider,
                    model,
                    account.id.clone(),
                    UpstreamTransport::new(adapter.transport()).unwrap(),
                );
                let mut stream = adapter.execute(UpstreamAdapterInvocation {
                    operation: operation.clone(),
                    headers: vec![],
                    context,
                    metadata,
                    account: account.clone(),
                });
                let mut completed = false;
                let mut failure = None;
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(event) => {
                            completed |= event
                                .canonical_facts()
                                .iter()
                                .any(|fact| matches!(fact, GatewayEvent::Completed(_)))
                        }
                        Err(error) => {
                            failure = Some(error);
                            break;
                        }
                    }
                }
                if accepted {
                    assert!(
                        failure.is_none(),
                        "streaming={streaming} upstream={upstream}: {failure:?}"
                    );
                    assert!(completed);
                } else {
                    assert_eq!(failure.unwrap().send_state(), UpstreamSendState::NotSent);
                }
            }
            let requests = server
                .received_requests()
                .await
                .unwrap()
                .into_iter()
                .filter(|request| request.body.len() > 1024 * 1024)
                .collect::<Vec<_>>();
            assert_eq!(requests.len(), 2);
            for request in requests {
                assert_eq!(request.body.as_slice(), expected.as_ref());
            }
            drop(generation);
            runtime.shutdown().await;
            super::wait_until_empty(cache.path()).await;
        }
    }
}
