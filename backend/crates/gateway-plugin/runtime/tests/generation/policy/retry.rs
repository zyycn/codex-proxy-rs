//! 验证请求与重试插件的服务调用、网络发送及正文映射对透明重放的影响

use super::*;
use gateway_core::{
    engine::{
        AttemptContext,
        execution::{
            ExecutionRequestMetadata, ExecutionService, ExecutionSession, PreparedExecutionRequest,
            PreparedRootExecution, StartExecution,
        },
        provider::{
            Provider, ProviderCallMetadata, ProviderRegistry, ProviderRequest, ProviderStream,
        },
    },
    error::{ProviderError, ProviderErrorKind, TransientRetryPolicy},
    event::{ProtocolWireEvent, ProviderEvent},
    routing::{
        ModelCapabilities, ProviderCatalogGeneration, ProviderModelCapabilities, UpstreamModelId,
    },
    upstream::{UpstreamSendState, UpstreamTransport},
};
use gateway_protocol::openai::sse::encode_sse_event;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct RetryableProvider {
    account: ProviderAccountId,
    calls: AtomicUsize,
    prelude: bool,
}

#[async_trait::async_trait]
impl Provider for RetryableProvider {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn catalog_generation(&self) -> ProviderCatalogGeneration {
        ProviderCatalogGeneration::default()
    }

    async fn query_model_capabilities(
        &self,
    ) -> Result<Vec<ProviderModelCapabilities>, ProviderError> {
        Ok(vec![ProviderModelCapabilities::new(
            UpstreamModelId::new("retry-fixture").unwrap(),
            ModelCapabilities::new(BTreeSet::from([OperationKind::Generate]), None),
        )])
    }

    async fn execute(
        self: Arc<Self>,
        request: ProviderRequest,
        context: AttemptContext,
    ) -> Result<ProviderStream, ProviderError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) != 0 {
            if self.prelude {
                assert!(context.excluded_accounts().contains(&self.account));
            }
            return Err(ProviderError::new(
                ProviderErrorKind::NoEligibleAccount,
                UpstreamSendState::NotSent,
            ));
        }
        let mut events = Vec::new();
        let failure = if self.prelude {
            assert!(context.allows_replayable_prelude());
            let created = ProtocolWireEvent::json(
                "openai",
                Some("response.created".into()),
                serde_json::json!({
                    "type":"response.created", "response":{"id":"resp_1","output":[]}
                }),
            )
            .unwrap();
            events.push(Ok(ProviderEvent::wire(created).with_replayable_prelude()));
            // 模拟容量拒绝且同账号重试已耗尽，只允许换号
            ProviderError::new(
                ProviderErrorKind::UpstreamCapacityUnavailable,
                UpstreamSendState::Sent,
            )
            .with_transient_retry(
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
                TransientRetryPolicy::RetryThenRotateAccount,
            )
            .with_same_account_retry_blocked()
        } else {
            ProviderError::new(ProviderErrorKind::Transport, UpstreamSendState::NotSent)
        };
        events.push(Err(failure.with_replay_safe()));
        Ok(ProviderStream::new(
            ProviderCallMetadata::new(
                request.candidate().provider().clone(),
                request.candidate().upstream_model().cloned().unwrap(),
                self.account.clone(),
                UpstreamTransport::new("http").unwrap(),
            ),
            futures::stream::iter(events),
            (),
        ))
    }
}

fn retry_metadata(transport: ClientTransport) -> ExecutionRequestMetadata {
    ExecutionRequestMetadata {
        protocol: "openai".into(),
        endpoint: "/v1/responses".into(),
        transport,
        stream: transport == ClientTransport::HttpSse,
        client_ip: None,
        user_agent: None,
        previous_response_id: None,
    }
}

#[tokio::test]
async fn retry_callback_effects_survive_success_failure_and_cancellation() {
    for outcome in [
        "none",
        "not_sent",
        "sent",
        "ambiguous",
        "fault",
        "cancelled",
        "early_result",
        "service",
        "service_error",
        "service_missing",
        "service_invalid",
        "service_unbound",
        "policy_fault",
        "policy_invalid",
    ] {
        let Some(environment) = Environment::create().await else {
            return;
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = if outcome == "not_sent" {
            "not-an-http-url".to_owned()
        } else {
            format!("http://{}/effect", listener.local_addr().unwrap())
        };
        let accepted = Arc::new(AtomicUsize::new(0));
        let requests = accepted.clone();
        let marker = environment.directory.path().join("http-received");
        let received = marker.clone();
        let service_marker = environment.directory.path().join("service-result.jsonl");
        let is_service = outcome.starts_with("service");
        let is_http = outcome != "none" && !is_service && !outcome.starts_with("policy_");
        let service_request = match outcome {
            "service_invalid" => serde_json::json!({"operation":123}),
            "service_missing" => serde_json::json!({"operation":"settings.missing", "input":null}),
            "service_error" => {
                serde_json::json!({"operation":"settings.preview_client_profile", "input":["missing-provider", null]})
            }
            _ => serde_json::json!({"operation":"settings.load", "input":null}),
        };
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 1024];
            assert_ne!(
                stream.read(&mut buffer).await.unwrap(),
                0,
                "HTTP request bytes"
            );
            requests.fetch_add(1, Ordering::SeqCst);
            std::fs::write(received, []).unwrap();
            if matches!(outcome, "cancelled" | "early_result") {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            if outcome != "ambiguous" {
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                    .await;
            }
        });
        environment
            .install_plugin(serde_json::json!({
                "retry_decision":{"decision":if outcome == "policy_invalid" { "invalid" } else { "retry" }},
                "retry_http_url":is_http.then_some(url),
                "retry_fault":matches!(outcome, "fault" | "policy_fault"),
                "retry_http_return_marker":(outcome == "early_result").then_some(marker),
                "retry_service_request":is_service.then_some(service_request),
                "retry_service_marker":service_marker,
                "call_budgets_ms":{"retry":500},
            }))
            .await;
        let key = "sk-retry-effects-fixture";
        environment.client_key("key_retry_effects", key).await;
        let provider = Arc::new(RetryableProvider {
            account: environment.account(None).await,
            calls: AtomicUsize::new(0),
            prelude: false,
        });
        let (runtime, core) = environment
            .runtime_with_providers(
                RpcLimits::default(),
                ProviderRegistry::new([provider.clone() as Arc<dyn Provider>]).unwrap(),
            )
            .await;
        let admin = if is_service && outcome != "service_unbound" {
            let admin = environment.bind_admin_accounts(&runtime, &core).await;
            runtime
                .bind_services(&admin.services().public_services())
                .unwrap();
            Some(admin)
        } else {
            None
        };
        let execution = core.execution_service();
        let mut started = execution
            .start(StartExecution {
                client: execution.authenticate(key).unwrap(),
                public_model: PublicModelId::new("retry-fixture").unwrap(),
                operation: operation(),
                metadata: retry_metadata(ClientTransport::HttpJson),
            })
            .await
            .unwrap();
        assert!(started.session.collect_uncommitted().await.is_err());
        started.session.detach_finalize().await;
        assert_eq!(
            provider.calls.load(Ordering::SeqCst),
            if matches!(
                outcome,
                "none" | "not_sent" | "service_missing" | "service_invalid" | "service_unbound"
            ) {
                2
            } else {
                1
            },
            "{outcome}"
        );
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            usize::from(is_http && outcome != "not_sent"),
            "{outcome}"
        );
        if is_service {
            let record: serde_json::Value = serde_json::from_str(
                std::fs::read_to_string(service_marker)
                    .unwrap()
                    .lines()
                    .next()
                    .unwrap(),
            )
            .unwrap();
            match outcome {
                "service" => assert!(record.get("Ok").is_some(), "{record}"),
                "service_error" | "service_missing" => {
                    assert!(record.get("Err").is_some(), "{record}")
                }
                _ => assert!(record.get("callback_error").is_some(), "{record}"),
            }
        }
        server.abort();
        let _ = server.await;
        if admin.is_none() {
            environment.release_plugin_accounts(&runtime);
        }
        drop(admin);
        drop(core);
        runtime.shutdown().await;
        environment.close().await;
    }
}

// 模拟协议层在中间件拿到响应前预读首批，交付后继续驱动原会话
struct PreludeBody {
    session: Box<dyn ExecutionSession>,
    frame: Option<MiddlewareFrame>,
}

impl MiddlewareBody for PreludeBody {
    fn disable_prelude_replay(&mut self) {
        self.session.disable_prelude_replay();
    }

    fn next_frame(&mut self) -> BoxFuture<'_, Result<Option<MiddlewareFrame>, MiddlewareError>> {
        Box::pin(async move { Ok(self.frame.take()) })
    }

    fn commit_downstream(
        &mut self,
        status: Option<u16>,
    ) -> BoxFuture<'_, Result<(), MiddlewareError>> {
        Box::pin(async move {
            self.session.commit_downstream(status).await.unwrap();
            // 首次尝试在前导之后失败，若能重试则第二次没有可用账号
            assert!(self.session.next_event().await.is_err());
            Ok(())
        })
    }

    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        self.session.detach_finalize()
    }
}

fn request_retry_next(
    execution: Arc<dyn ExecutionService>,
    prepared: PreparedRootExecution,
    prelude: bool,
) -> MiddlewareNext {
    gateway_core::middleware::compose(Vec::new(), move |_| {
        Box::pin(async move {
            let request = PreparedExecutionRequest {
                public_model: PublicModelId::new("retry-fixture").unwrap(),
                operation: operation(),
                metadata: retry_metadata(ClientTransport::HttpSse),
            };
            let mut session = execution
                .start_prepared(prepared, request)
                .await
                .unwrap()
                .session;
            let first = session.next_event().await;
            let (status, frame) = if prelude {
                let events = first.unwrap().unwrap().into_provider_events();
                assert!(events[0].is_replayable_prelude());
                let wire = events[0].wire_event().unwrap();
                let sse = encode_sse_event(wire.event_type().unwrap(), &wire.data().to_string());
                let frame = MiddlewareFrame::new(sse.into(), MiddlewareFraming::SseEvent, false);
                (200, Some(frame))
            } else {
                assert!(first.is_err());
                (503, None)
            };
            Ok(MiddlewareResponse::new(
                "openai".into(),
                status,
                vec![],
                Box::new(PreludeBody { session, frame }),
            ))
        })
    })
}

#[tokio::test]
async fn request_middleware_preserves_safe_retries_before_output_and_after_a_passthrough_prelude() {
    use serde_json::json;

    for (case, expected_calls) in [
        ("passthrough", 2),
        ("mapped", 1),
        ("other_service", 1),
        ("before_output", 2),
        ("service_middleware", 1),
    ] {
        let prelude = !matches!(case, "before_output" | "service_middleware");
        let mapped = case == "mapped";
        let Some(environment) = Environment::create().await else {
            return;
        };
        let marker = environment.directory.path().join("request.jsonl");
        let service = if case == "other_service" {
            json!({"operation":"settings.load","input":null})
        } else {
            json!({"operation":"pricing.evaluate","input":{"items":[{
                "id":"quote","provider":"openai","model":"retry-fixture",
                "tokens":{"input_tokens":"10","output_tokens":"0","cached_input_tokens":"0",
                    "cache_write_input_tokens":"0","image_input_tokens":"0","image_output_tokens":"0"},
                "price":{"kind":"current"}
            }]}})
        };
        let records = environment.directory.path().join("services.jsonl");
        if case == "service_middleware" {
            environment
                .install_plugin(json!({"service":true,"mode":"passthrough","records":records}))
                .await;
        }
        environment.install_plugin(json!({
            "plugin_id":"test.request",
            "middleware_marker":marker, "middleware_service_request":service,
            "middleware_map_body":mapped,
            "middleware_mapped_body":"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\n",
        })).await;
        let key = "sk-request-pricing-fixture";
        environment.client_key("key_request_pricing", key).await;
        let provider = Arc::new(RetryableProvider {
            account: environment.account(None).await,
            calls: AtomicUsize::new(0),
            prelude,
        });
        let (runtime, core) = environment
            .runtime_with_providers(
                RpcLimits::default(),
                ProviderRegistry::new([provider.clone() as Arc<dyn Provider>]).unwrap(),
            )
            .await;
        let admin = environment.bind_admin_accounts(&runtime, &core).await;
        runtime
            .bind_services(&admin.services().public_services())
            .unwrap();
        let execution = core.execution_service();
        let prepared = execution
            .prepare_execution(execution.authenticate(key).unwrap())
            .await
            .unwrap();
        let plan = execution.middleware_plan(&prepared).unwrap();
        let context = prepared.middleware_context(
            request_target(
                prepared.request_id().clone(),
                ClientTransport::HttpSse,
                "retry-fixture",
            ),
            prepared.extension_scope(),
        );
        let next = request_retry_next(execution, prepared, prelude);
        let request = MiddlewareRequest::new(
            "openai",
            vec![],
            Bytes::from_static(br#"{"model":"retry-fixture","stream":true}"#),
        );
        let mut body = plan
            .handle(context, request, next)
            .await
            .unwrap_or_else(|error| panic!("{case}: {error:?}"))
            .into_parts()
            .3;
        if prelude {
            let frame = body.next_frame().await.unwrap().unwrap();
            assert_eq!(frame.transformed(), mapped);
            body.commit_downstream(Some(200)).await.unwrap();
        }
        body.close().await;
        assert_eq!(
            provider.calls.load(Ordering::SeqCst),
            expected_calls,
            "{case}"
        );
        assert_eq!(std::fs::read_to_string(marker).unwrap().lines().count(), 1);
        if case == "service_middleware" {
            let calls = std::fs::read_to_string(records).unwrap();
            assert!(calls.lines().any(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["operation"]
                    == "pricing.evaluate"
            }));
        }
        drop(plan);
        drop(admin);
        drop(core);
        runtime.shutdown().await;
        environment.close().await;
    }
}
