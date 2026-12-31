//! 请求中间件的改写、交付状态与发布代次持有测试

mod cold;
mod outbound;

use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use futures::future::BoxFuture;
use futures::{StreamExt, stream};
use gateway_core::account::ProviderAccountId;
use gateway_core::account::scope::AccountGroupId;
use gateway_core::engine::ModelRequestId;
use gateway_core::engine::execution::ClientTransport;
use gateway_core::engine::extensions::{
    ExecutionExtensionIndex, ExecutionExtensionPlans, ExtensionCallScope,
};
use gateway_core::engine::middleware::{
    FrozenMiddlewarePlan, MiddlewareAuthority, MiddlewareBody, MiddlewareContext, MiddlewareError,
    MiddlewareFrame, MiddlewareHeader, MiddlewareMount, MiddlewareNext, MiddlewarePlan,
    MiddlewareRequest, MiddlewareResponse, MiddlewareTarget,
};
use gateway_core::engine::provider::{
    ProviderCallMetadata, ProviderMiddlewareTerminal, ProviderStream, execute_attempt_middleware,
};
use gateway_core::event::{GatewayEvent, ProtocolWireEvent, ProviderEvent, ResponseMeta};
use gateway_core::identity::ProviderKind;
use gateway_core::lifecycle::CancellationToken;
use gateway_core::operation::{GenerateRequest, Operation, OperationKind, ProtocolPayload};
use gateway_core::policy::ClientApiKeyId;
use gateway_core::routing::UpstreamModelId;
use gateway_core::routing::extensions::{ExtensionSetId, ExtensionSetLease, ExtensionSetReference};
use gateway_core::upstream::UpstreamTransport;
use serde_json::{Value, json};

#[derive(Debug)]
struct RewritingPlan {
    calls: Arc<AtomicUsize>,
}

impl MiddlewarePlan for RewritingPlan {
    fn handle(
        &self,
        context: MiddlewareContext,
        request: MiddlewareRequest,
        next: MiddlewareNext,
    ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
        assert_eq!(context.mount(), MiddlewareMount::Attempt);
        assert_eq!(context.attempt_index(), NonZeroU32::new(1));
        assert_eq!(context.operation(), Some(OperationKind::Generate));
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let (protocol, headers, body) = request.into_parts();
            let mut body: Value =
                serde_json::from_slice(&body).map_err(|_| MiddlewareError::Fault)?;
            body["input"] = json!("rewritten by middleware");
            let response = next
                .run(MiddlewareRequest::new(
                    protocol,
                    headers,
                    Bytes::from(serde_json::to_vec(&body).map_err(|_| MiddlewareError::Fault)?),
                ))
                .await?;
            let (protocol, status, headers, body, envelope) = response.into_parts();
            let response = MiddlewareResponse::new(
                protocol,
                status,
                headers,
                Box::new(RewritingBody { inner: body }),
            );
            Ok(match envelope {
                Some(envelope) => response.with_envelope(envelope),
                None => response,
            })
        })
    }
}

struct RewritingBody {
    inner: Box<dyn MiddlewareBody>,
}

impl MiddlewareBody for RewritingBody {
    fn next_frame(&mut self) -> BoxFuture<'_, Result<Option<MiddlewareFrame>, MiddlewareError>> {
        Box::pin(async move {
            let Some(frame) = self.inner.next_frame().await? else {
                return Ok(None);
            };
            let (bytes, framing, terminal, envelope) = frame.into_parts();
            let mut body: Value =
                serde_json::from_slice(&bytes).map_err(|_| MiddlewareError::Fault)?;
            body["middleware"] = json!(true);
            let frame = MiddlewareFrame::new(
                Bytes::from(serde_json::to_vec(&body).map_err(|_| MiddlewareError::Fault)?),
                framing,
                terminal,
            );
            Ok(Some(match envelope {
                Some(envelope) => frame.with_envelope(envelope),
                None => frame,
            }))
        })
    }

    fn commit_downstream(
        &mut self,
        client_status_code: Option<u16>,
    ) -> BoxFuture<'_, Result<(), MiddlewareError>> {
        self.inner.commit_downstream(client_status_code)
    }

    fn record_client_status(
        &mut self,
        client_status_code: u16,
    ) -> BoxFuture<'_, Result<(), MiddlewareError>> {
        self.inner.record_client_status(client_status_code)
    }

    fn is_finalized(&self) -> bool {
        self.inner.is_finalized()
    }

    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        let Self { inner } = *self;
        inner.close()
    }
}

#[derive(Debug)]
struct ReadyGeneration;

impl ExtensionSetLease for ReadyGeneration {
    fn is_ready(&self) -> bool {
        true
    }
}

fn context() -> MiddlewareContext {
    MiddlewareContext::new(
        MiddlewareTarget {
            request_id: ModelRequestId::new("req_middleware_owned_next").unwrap(),
            mount: MiddlewareMount::Attempt,
            attempt_index: NonZeroU32::new(1),
            operation: Some(OperationKind::Generate),
            endpoint: "/v1/responses".to_owned(),
            transport: ClientTransport::HttpJson,
            provider: Some(ProviderKind::new("openai").unwrap()),
            model: Some("gpt-test".to_owned()),
            account_id: Some(ProviderAccountId::new("acct_middleware").unwrap()),
        },
        MiddlewareAuthority {
            client_key_id: ClientApiKeyId::new("key_middleware").unwrap(),
            account_group_ids: Arc::<[AccountGroupId]>::from([]),
            cancellation: CancellationToken::new(),
            deadline: (SystemTime::now() + Duration::from_secs(5)).into(),
            extension_scope: ExtensionCallScope::default(),
            execution_effects: None,
        },
    )
}

fn operation() -> Operation {
    Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            "openai",
            json!({"model":"gpt-test","input":"original"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap(),
    ))
}

fn body_operation(body: &Value) -> Operation {
    Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", body.as_object().unwrap().clone()).unwrap(),
    ))
}

#[test]
fn messages_capability_declaration_rechecks_native_body_and_keeps_input_requirements() {
    use gateway_core::{engine::middleware::MiddlewareCapabilityDeclaration, operation::Feature};
    let original = json!({"max_tokens":0,"messages":[{"role":"user","content":[{"type":"image","source":{"type":"url","url":"https://example.test/image.png"}}]}],"thinking":{"type":"enabled","budget_tokens":1024},"tools":[{"name":"lookup","input_schema":{"type":"object"}}]});
    let mut converted = original.clone();
    converted.as_object_mut().unwrap().remove("thinking");
    let request = MiddlewareRequest::new(
        "anthropic",
        vec![],
        serde_json::to_vec(&original).unwrap().into(),
    )
    .replace_parts(
        "anthropic".into(),
        vec![],
        serde_json::to_vec(&converted).unwrap().into(),
        Some(MiddlewareCapabilityDeclaration {
            handled: [Feature::Reasoning].into(),
            required: Default::default(),
        }),
    )
    .unwrap();
    let operation = request
        .apply_capabilities(Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("anthropic", converted.as_object().unwrap().clone())
                .unwrap(),
        )))
        .unwrap();
    assert_eq!(
        operation.capability_requirements().features(),
        &[Feature::Tools, Feature::Vision].into()
    );
    assert!(
        request
            .replace_parts(
                "openai".into(),
                vec![],
                Bytes::from_static(b"{}"),
                Some(MiddlewareCapabilityDeclaration {
                    handled: [Feature::Tools].into(),
                    required: Default::default()
                })
            )
            .is_err()
    );
}

#[test]
fn capability_declaration_preserves_original_semantics_and_recomputes_upstream_needs() {
    use gateway_core::{engine::middleware::MiddlewareCapabilityDeclaration, operation::Feature};
    let original = json!({"model":"gpt-test","input":"answer", "tools":[{"type":"function"}],
        "text":{"format":{"type":"json_schema","schema":{"type":"object"}}}});
    let mut converted = original.clone();
    converted.as_object_mut().unwrap().remove("text");
    converted["input"] = json!(
        "Return an object matching the supplied schema; the middleware validates the response."
    );
    let request = MiddlewareRequest::new(
        "openai",
        vec![],
        serde_json::to_vec(&original).unwrap().into(),
    )
    .replace_parts(
        "openai".into(),
        vec![],
        serde_json::to_vec(&converted).unwrap().into(),
        Some(MiddlewareCapabilityDeclaration {
            handled: [Feature::JsonSchema].into(),
            required: [Feature::Reasoning].into(),
        }),
    )
    .unwrap();
    let operation = request
        .apply_capabilities(body_operation(&converted))
        .unwrap();
    assert_eq!(
        operation.capability_requirements().features(),
        &[Feature::Tools, Feature::Reasoning].into()
    );
    assert_eq!(
        request.body().as_ref(),
        serde_json::to_vec(&converted).unwrap()
    );

    // 后续普通正文修改也不能删掉未承担的原始语义，或藏起实际新增的需求
    converted.as_object_mut().unwrap().remove("tools");
    converted["input"] = json!([{
        "role": "user",
        "content": [{"type": "input_image", "image_url": "https://example.com/image.png"}]
    }]);
    let request = request
        .replace_parts(
            "openai".into(),
            vec![],
            serde_json::to_vec(&converted).unwrap().into(),
            None,
        )
        .unwrap();
    let operation = request
        .apply_capabilities(body_operation(&converted))
        .unwrap();
    assert_eq!(
        operation.capability_requirements().features(),
        &[Feature::Tools, Feature::Reasoning, Feature::Vision].into()
    );
    let changed = operation
        .replace_middleware_wire(
            "openai",
            serde_json::to_vec(&json!({"input":"answer","text":{"format":{"type":"json_schema"}}}))
                .unwrap()
                .into(),
        )
        .unwrap();
    assert!(
        changed
            .capability_requirements()
            .features()
            .contains(&Feature::JsonSchema)
    );
}

#[test]
fn capability_declaration_cannot_erase_remaining_or_invented_features_or_native_continuation() {
    use gateway_core::{engine::middleware::MiddlewareCapabilityDeclaration, operation::Feature};
    let source = json!({"tools":[{"type":"function"}],"previous_response_id":"resp-original"});
    let request = MiddlewareRequest::new(
        "openai",
        vec![],
        serde_json::to_vec(&source).unwrap().into(),
    );
    for (handled, body) in [
        (Feature::Tools, source),
        (Feature::JsonSchema, json!({"input":"removed"})),
        (Feature::NativeContinuation, json!({"input":"removed"})),
    ] {
        assert!(
            request
                .clone()
                .replace_parts(
                    "openai".into(),
                    vec![],
                    serde_json::to_vec(&body).unwrap().into(),
                    Some(MiddlewareCapabilityDeclaration {
                        handled: [handled].into(),
                        required: Default::default()
                    })
                )
                .is_err()
        );
    }
    let converted = json!({"input":"tools converted"});
    let request = request
        .replace_parts(
            "openai".into(),
            vec![],
            serde_json::to_vec(&converted).unwrap().into(),
            Some(MiddlewareCapabilityDeclaration {
                handled: [Feature::Tools].into(),
                required: Default::default(),
            }),
        )
        .unwrap();
    assert!(
        request
            .apply_capabilities(body_operation(&converted))
            .unwrap()
            .capability_requirements()
            .features()
            .contains(&Feature::NativeContinuation)
    );
}

#[test]
fn attempt_middleware_consumes_owned_next_once_and_preserves_host_envelopes() {
    futures::executor::block_on(async {
        let plan_calls = Arc::new(AtomicUsize::new(0));
        let terminal_calls = Arc::new(AtomicUsize::new(0));
        let index = ExecutionExtensionIndex::default();
        let id = ExtensionSetId::new("middleware-generation".to_owned()).unwrap();
        let reference = ExtensionSetReference::new(id.clone(), Arc::new(ReadyGeneration));
        let owner = index
            .register(
                id.clone(),
                Arc::new(ExecutionExtensionPlans {
                    middleware: Some(Arc::new(RewritingPlan {
                        calls: Arc::clone(&plan_calls),
                    })),
                    upstream_adapters: None,
                }),
            )
            .unwrap();
        assert!(
            index
                .register(
                    id,
                    Arc::new(ExecutionExtensionPlans {
                        middleware: Some(Arc::new(RewritingPlan {
                            calls: Arc::new(AtomicUsize::new(0)),
                        })),
                        upstream_adapters: None
                    }),
                )
                .is_err(),
            "同一发布代次不能静默替换中间件计划",
        );
        let plan = index.middleware(&reference).unwrap();

        let terminal: ProviderMiddlewareTerminal = {
            let terminal_calls = Arc::clone(&terminal_calls);
            Box::new(move |operation, headers| {
                terminal_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    assert!(headers.is_empty());
                    let Operation::Generate(request) = operation else {
                        panic!("middleware fixture expects generate operation")
                    };
                    assert_eq!(
                        request.protocol_payload().body()["input"],
                        "rewritten by middleware",
                    );
                    let response = ResponseMeta::new("response-middleware", "gpt-test");
                    let event = |kind: &str, fact| {
                        ProviderEvent::canonical_with_wire(
                            vec![fact],
                            ProtocolWireEvent::json(
                                "openai",
                                Some(kind.to_owned()),
                                json!({"type":kind}),
                            )
                            .unwrap(),
                        )
                    };
                    let metadata = ProviderCallMetadata::new(
                        ProviderKind::new("openai").unwrap(),
                        UpstreamModelId::new("gpt-test").unwrap(),
                        ProviderAccountId::new("acct_middleware").unwrap(),
                        UpstreamTransport::new("http_json").unwrap(),
                    );
                    Ok(ProviderStream::new(
                        metadata,
                        stream::iter([
                            Ok(event(
                                "response.created",
                                GatewayEvent::Started(response.clone()),
                            )),
                            Ok(event(
                                "response.completed",
                                GatewayEvent::Completed(response),
                            )),
                        ]),
                        (),
                    ))
                })
            })
        };

        let mut stream = execute_attempt_middleware(
            Some(&plan),
            context(),
            operation(),
            ClientTransport::HttpJson,
            terminal,
        )
        .await
        .unwrap();
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event.unwrap());
        }

        assert_eq!(plan_calls.load(Ordering::SeqCst), 1);
        assert_eq!(terminal_calls.load(Ordering::SeqCst), 1);
        assert_eq!(stream.metadata().provider().as_str(), "openai");
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|event| {
            event
                .wire_event()
                .and_then(ProtocolWireEvent::raw_json_body)
                .and_then(|body| serde_json::from_slice::<Value>(body).ok())
                .is_some_and(|body| body["middleware"] == json!(true))
        }));
        assert!(matches!(
            events[0].canonical_facts(),
            [GatewayEvent::Started(_)]
        ));
        assert!(matches!(
            events[1].canonical_facts(),
            [GatewayEvent::Completed(_)]
        ));

        drop(owner);
    });
}

#[derive(Debug)]
struct AddingHeaderPlan {
    headers: Vec<MiddlewareHeader>,
}

impl MiddlewarePlan for AddingHeaderPlan {
    fn handle(
        &self,
        _context: MiddlewareContext,
        request: MiddlewareRequest,
        next: MiddlewareNext,
    ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
        let added_headers = self.headers.clone();
        Box::pin(async move {
            let (protocol, mut headers, body) = request.into_parts();
            headers.extend(added_headers);
            next.run(MiddlewareRequest::new(protocol, headers, body))
                .await
        })
    }
}

fn header_plan(generation: &str, headers: Vec<MiddlewareHeader>) -> FrozenMiddlewarePlan {
    FrozenMiddlewarePlan::new(
        Arc::new(AddingHeaderPlan { headers }),
        ExtensionSetReference::new(
            ExtensionSetId::new(generation.to_owned()).unwrap(),
            Arc::new(ReadyGeneration),
        ),
    )
}

fn empty_provider_stream() -> ProviderStream {
    ProviderStream::new(
        ProviderCallMetadata::new(
            ProviderKind::new("openai").unwrap(),
            UpstreamModelId::new("gpt-test").unwrap(),
            ProviderAccountId::new("acct_middleware").unwrap(),
            UpstreamTransport::new("http_json").unwrap(),
        ),
        stream::empty(),
        (),
    )
}

#[test]
fn attempt_passthrough_preserves_parsed_wire_for_every_client_transport() {
    futures::executor::block_on(async {
        for transport in [
            ClientTransport::HttpJson,
            ClientTransport::HttpSse,
            ClientTransport::WebSocket,
        ] {
            let plan = header_plan("middleware-passthrough", Vec::new());
            let payload = json!({"type":"response.completed","response":{"id":"resp_passthrough","status":"completed","output":[]}});
            let wire = ProtocolWireEvent::json(
                "openai",
                Some("response.completed".to_owned()),
                payload.clone(),
            )
            .unwrap();
            let terminal: ProviderMiddlewareTerminal = Box::new(move |_, _| {
                Box::pin(async move {
                    Ok(ProviderStream::new(
                        empty_provider_stream().metadata().clone(),
                        stream::iter([Ok(ProviderEvent::wire(wire))]),
                        (),
                    ))
                })
            });
            let mut result = execute_attempt_middleware(
                Some(&plan),
                context(),
                operation(),
                transport,
                terminal,
            )
            .await
            .unwrap();
            let event = result.next().await.unwrap().unwrap();
            let wire = event.wire_event().unwrap();
            assert!(wire.has_json_data(), "{transport:?} 必须保留客户端终态语义");
            assert_eq!(wire.data(), &payload);
        }
    });
}

#[test]
fn attempt_preserves_original_bytes_and_frames_sse_metadata_safely() {
    use ClientTransport::{HttpJson, HttpSse};
    use gateway_core::engine::middleware::MiddlewareFraming;

    #[derive(Debug)]
    struct InspectingPlan {
        expected: &'static str,
        framing: MiddlewareFraming,
    }

    impl MiddlewarePlan for InspectingPlan {
        fn handle(
            &self,
            _: MiddlewareContext,
            request: MiddlewareRequest,
            next: MiddlewareNext,
        ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
            let expected = self.expected;
            let framing = self.framing;
            Box::pin(async move {
                let (protocol, status, headers, mut body, envelope) =
                    next.run(request).await?.into_parts();
                let frame = body.next_frame().await?.expect("provider event");
                assert_eq!(frame.framing(), framing);
                assert_eq!(frame.bytes().as_ref(), expected.as_bytes());
                Ok(MiddlewareResponse::new(protocol, status, headers, body)
                    .with_envelope(envelope.expect("provider metadata")))
            })
        }
    }

    futures::executor::block_on(async {
        let events = [
            (
                "future.event",
                "event-1",
                "id: event-1\nretry: 10\nevent: future.event\ndata: {\"value\":1}\n\n",
            ),
            (
                "future.event\ndata: injected\n\n",
                "event-1\r\ndata: injected\r\n\r\n",
                "retry: 10\ndata: {\"value\":1}\n\n",
            ),
            ("", "event\0id", "retry: 10\ndata: {\"value\":1}\n\n"),
        ]
        .map(|(event_type, id, expected)| {
            let wire = ProtocolWireEvent::json_with_sse_metadata(
                "openai",
                Some(event_type.to_owned()),
                json!({"value":1}),
                Some(id.to_owned()),
                Some(10),
            )
            .unwrap();
            (HttpSse, wire, expected, MiddlewareFraming::SseEvent)
        });
        let json = r#"{ "data": ["\u4e2d"] }"#;
        let fallback =
            ProtocolWireEvent::raw_json("openai", Bytes::from_static(json.as_bytes())).unwrap();
        let websocket =
            ProtocolWireEvent::json("openai", None, serde_json::from_str(json).unwrap())
                .unwrap()
                .with_raw_websocket_message(json);
        let text = "opaque WebSocket text";
        let opaque = ProtocolWireEvent::raw_websocket("openai", text).unwrap();
        for (transport, wire, expected, framing) in events.into_iter().chain([
            (HttpSse, fallback, json, MiddlewareFraming::JsonDocument),
            (HttpJson, websocket, json, MiddlewareFraming::JsonDocument),
            (HttpJson, opaque, text, MiddlewareFraming::RawBytes),
        ]) {
            let plan = FrozenMiddlewarePlan::new(
                Arc::new(InspectingPlan { expected, framing }),
                ExtensionSetReference::new(
                    ExtensionSetId::new("sse-metadata".to_owned()).unwrap(),
                    Arc::new(ReadyGeneration),
                ),
            );
            let terminal: ProviderMiddlewareTerminal = Box::new(move |_, _| {
                Box::pin(async move {
                    Ok(ProviderStream::new(
                        empty_provider_stream().metadata().clone(),
                        stream::iter([Ok(ProviderEvent::wire(wire))]),
                        (),
                    ))
                })
            });

            let mut stream = execute_attempt_middleware(
                Some(&plan),
                context(),
                operation(),
                transport,
                terminal,
            )
            .await
            .unwrap();
            // 首次轮询才会放行 next，检查器已消费唯一一帧
            assert!(stream.next().await.is_none());
        }
    });
}

#[test]
fn attempt_middleware_preserves_multi_value_and_authentication_headers() {
    futures::executor::block_on(async {
        let allowed_calls = Arc::new(AtomicUsize::new(0));
        let original = operation();
        let expected = original.clone();
        let allowed_terminal: ProviderMiddlewareTerminal = {
            let allowed_calls = Arc::clone(&allowed_calls);
            Box::new(move |operation, headers| {
                let (Operation::Generate(actual), Operation::Generate(expected)) =
                    (operation, expected)
                else {
                    panic!("expected generation request")
                };
                assert!(std::ptr::eq(
                    actual.protocol_payload(),
                    expected.protocol_payload()
                ));
                allowed_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    assert_eq!(headers.len(), 2);
                    assert!(
                        headers
                            .iter()
                            .all(|header| header.name() == "x-business-context")
                    );
                    assert_eq!(headers[0].value().as_ref(), b"tenant-public");
                    assert_eq!(headers[1].value().as_ref(), b"trace-public");
                    Ok(empty_provider_stream())
                })
            })
        };
        let allowed = header_plan(
            "middleware-business-header",
            vec![
                MiddlewareHeader::new("x-business-context", Bytes::from_static(b"tenant-public")),
                MiddlewareHeader::new("x-business-context", Bytes::from_static(b"trace-public")),
            ],
        );

        execute_attempt_middleware(
            Some(&allowed),
            context(),
            original,
            ClientTransport::HttpJson,
            allowed_terminal,
        )
        .await
        .unwrap();
        assert_eq!(allowed_calls.load(Ordering::SeqCst), 1);

        let calls = Arc::new(AtomicUsize::new(0));
        let terminal: ProviderMiddlewareTerminal = {
            let calls = calls.clone();
            Box::new(move |_, headers| {
                calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    assert_eq!(headers[0].name(), "authorization");
                    assert_eq!(
                        headers[0].value(),
                        &Bytes::from_static(b"Bearer fixture-override")
                    );
                    Ok(empty_provider_stream())
                })
            })
        };
        let plan = header_plan(
            "middleware-authentication-header",
            vec![MiddlewareHeader::new(
                "authorization",
                Bytes::from_static(b"Bearer fixture-override"),
            )],
        );
        execute_attempt_middleware(
            Some(&plan),
            context(),
            operation(),
            ClientTransport::HttpJson,
            terminal,
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    });
}

#[derive(Debug)]
struct AddingImageTool;

impl MiddlewarePlan for AddingImageTool {
    fn handle(
        &self,
        _: MiddlewareContext,
        request: MiddlewareRequest,
        next: MiddlewareNext,
    ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
        Box::pin(async move {
            let (protocol, headers, body) = request.into_parts();
            let mut body: Value = serde_json::from_slice(&body).unwrap();
            body["tools"] = json!([{"type":"image_generation"}]);
            next.run(MiddlewareRequest::new(
                protocol,
                headers,
                serde_json::to_vec(&body).unwrap().into(),
            ))
            .await
        })
    }
}

#[test]
fn attempt_middleware_cannot_add_a_group_denied_feature() {
    use gateway_core::account::GroupPermissions;
    use gateway_core::account::{AccountSelectionPolicy, RotationStrategy};
    use gateway_core::engine::{AccountAttemptContext, AttemptContext, RequestAttemptContext};
    use gateway_core::error::ProviderErrorKind;
    use gateway_core::routing::{
        ClientRoutingScope, FrozenAccountScope, RoutingGroupSnapshot, RuntimeAccount,
        RuntimeAccountDirectory,
    };
    use gateway_core::upstream::UpstreamSendState;

    let provider = ProviderKind::new("openai").unwrap();
    let account = ProviderAccountId::new("acct_middleware").unwrap();
    let selected = AccountGroupId::new("grp_11111111111111111111111111111111").unwrap();
    let other = AccountGroupId::new("grp_22222222222222222222222222222222").unwrap();
    let directory = RuntimeAccountDirectory::new(
        [(
            account.clone(),
            RuntimeAccount::new(provider.clone(), [selected.clone()].into()),
        )]
        .into(),
    );
    let groups = ClientRoutingScope::restricted(
        vec![
            RoutingGroupSnapshot::new(selected.clone(), "Selected".into()),
            RoutingGroupSnapshot::new(other.clone(), "Other".into()),
        ],
        [selected.clone(), other.clone()].into(),
        [provider.clone()].into(),
    )
    .unwrap();
    for (image, allowed, other_allowed) in [
        (true, true, false),
        (true, false, false),
        (true, false, true),
        (false, true, false),
        (false, false, false),
        (false, false, true),
    ] {
        // 选号后追加的功能必须由该账号所在的组授权
        let grant = |enabled| GroupPermissions {
            image_generation: !image || enabled,
            subagents: image || enabled,
            ..Default::default()
        };
        let directory = directory.clone().with_group_permissions(
            [
                (selected.clone(), grant(allowed)),
                (other.clone(), grant(other_allowed)),
            ]
            .into(),
        );
        let scope = FrozenAccountScope::new(Arc::new(directory), groups.clone());
        let plan = if image {
            FrozenMiddlewarePlan::new(
                Arc::new(AddingImageTool),
                ExtensionSetReference::new(
                    ExtensionSetId::new("image-policy-test".to_owned()).unwrap(),
                    Arc::new(ReadyGeneration),
                ),
            )
        } else {
            header_plan(
                "subagent-policy-test",
                vec![MiddlewareHeader::new(
                    "x-openai-subagent",
                    Bytes::from_static(b"collab_spawn"),
                )],
            )
        };
        let request = RequestAttemptContext::new(
            ModelRequestId::new("req_group_permissions").unwrap(),
            ClientApiKeyId::new("key_group_permissions").unwrap(),
        )
        .with_middleware(
            Some(plan),
            Arc::from([]),
            "/v1/responses".into(),
            ClientTransport::HttpJson,
        );
        let attempt = AttemptContext::new(
            request,
            NonZeroU32::new(1).unwrap(),
            SystemTime::now() + Duration::from_secs(5),
            AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::new(1).unwrap()),
            AccountAttemptContext::new(Default::default(), None, None)
                .with_account_scope(Arc::new(scope)),
            None,
            CancellationToken::new(),
        );
        assert!(!attempt.allows_replayable_prelude());
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let result = futures::executor::block_on(attempt.execute_middleware(
            body_operation(&json!({"model":"gpt-test","input":"hello"})),
            provider.clone(),
            Some("gpt-test".into()),
            account.clone(),
            Box::new(move |operation, headers| {
                Box::pin(async move {
                    if image {
                        assert!(operation.image_generation_requested());
                    } else {
                        assert!(
                            headers
                                .iter()
                                .any(|header| header.name() == "x-openai-subagent")
                        );
                    }
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(empty_provider_stream())
                })
            }),
        ));
        assert_eq!(calls.load(Ordering::SeqCst), usize::from(allowed));
        if allowed {
            assert!(result.is_ok());
        } else {
            let error = match result {
                Err(error) => error,
                Ok(_) => panic!("group feature must be denied"),
            };
            assert_eq!(error.kind(), ProviderErrorKind::RequestPolicyDenied);
            assert_eq!(error.send_state(), UpstreamSendState::NotSent);
            let gateway = gateway_core::error::GatewayError::from_provider(&error);
            assert_eq!(
                gateway.client_error_code(),
                Some(if image {
                    "image_generation_disabled"
                } else {
                    "subagents_disabled"
                })
            );
            assert!(error.retry_is_prohibited());
        }
    }
}
