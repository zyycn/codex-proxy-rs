//! 作者注册完整性与各方法的阶段、元数据和载荷边界

use super::*;
use gateway_plugin_sdk::{
    Capability, Manifest,
    call::{
        catalog::ModelCatalogRegistrationV2,
        frontend_authentication::{FrontendAuthenticationIdentifier, FrontendAuthenticationResult},
        policy::{AccountScheduleDecision, ModelRouteDecision, RetryDecision},
        provider::{
            OperationId, ProviderCredential, ProviderEvent, ProviderPrice, ProviderRegistration,
            ProviderRequest, ProviderUpstream, UpstreamPath, UpstreamPathPurpose,
            UpstreamTransport,
        },
        registration::REGISTER_METHOD,
        upstream_adapter::UpstreamAdapterRegistration,
    },
    client::{Empty, MiddlewareCall, MiddlewarePlugin, RequestCall},
};

fn all_extensions() -> Manifest {
    let mut declarations = json!({});
    for capability in Capability::ALL {
        declarations[capability.identifier()] =
            json!({"version":capability.contract_versions()[0]});
    }
    declarations["middleware"]["stages"] = json!(Capability::Middleware.allowed_stages());
    Manifest::from_author_slice(&author_manifest(declarations, json!([]))).unwrap()
}

#[test]
fn every_declared_extension_requires_its_own_handler() {
    let manifest = all_extensions();
    for capability in Capability::ALL {
        let mut one = manifest.clone();
        one.contributes.retain(|c, _| c == capability);
        assert!(
            matches!(
                PluginBuilder::from_manifest(one).unwrap().build(),
                Err(AuthorError::MissingMethod(_))
            ),
            "{capability:?}"
        );
    }
}

#[test]
fn undeclared_duplicate_and_partial_registration_fail_before_the_session() {
    let source = author_manifest(json!({"frontend_authentication":{"version":2}}), json!([]));
    let builder = || PluginBuilder::from_json(&source).unwrap();
    let identifier = |_| async {
        Ok(TypedReply::new(FrontendAuthenticationIdentifier {
            identifier: "fixture".into(),
        }))
    };
    let undeclared = builder().on(methods::RECONCILE, |_| async {
        Ok(TypedReply::new(Empty {}))
    });
    assert!(matches!(
        undeclared,
        Err(AuthorError::Method("plugin.reconcile"))
    ));
    let missing = builder()
        .on(methods::FRONTEND_IDENTIFIER, identifier)
        .unwrap()
        .build();
    assert!(matches!(
        missing,
        Err(AuthorError::MissingMethod("frontend_auth.authenticate"))
    ));
    let duplicate = builder()
        .on(methods::FRONTEND_IDENTIFIER, identifier)
        .unwrap()
        .on(methods::FRONTEND_IDENTIFIER, identifier);
    assert!(matches!(
        duplicate,
        Err(AuthorError::Method("frontend_auth.identifier"))
    ));
}

#[test]
fn standalone_and_composed_middleware_require_the_same_mounts() {
    let mut manifest = all_extensions();
    manifest
        .contributes
        .retain(|c, _| *c == Capability::Middleware);
    let request = |_: RequestCall| async { unreachable!() };
    assert!(MiddlewarePlugin::new(&manifest.contributes, request).is_err());
    assert!(
        PluginBuilder::from_manifest(manifest.clone())
            .unwrap()
            .middleware(request)
            .is_err()
    );
    let all = |call: MiddlewareCall| async move { call.forward().await };
    assert!(MiddlewarePlugin::new(&manifest.contributes, all).is_ok());
    for stages in [
        vec![],
        vec![Stage::Attempt, Stage::Attempt],
        vec![Stage::Routing],
    ] {
        manifest
            .contributes
            .get_mut(&Capability::Middleware)
            .unwrap()
            .stages = stages;
        assert!(MiddlewarePlugin::new(&manifest.contributes, all).is_err());
        assert!(PluginBuilder::from_manifest(manifest.clone()).is_err());
    }
}

fn provider_registration() -> ProviderRegistration {
    ProviderRegistration {
        provider_id: "p-demo".into(),
        endpoints: vec![],
        display_name: "Demo".into(),
        protocol: "openai".into(),
        authentication_kinds: vec!["bearer".into()],
        upstream: Some(ProviderUpstream {
            base_url: "https://example.invalid".into(),
            paths: vec![UpstreamPath {
                path: "/generate".into(),
                purpose: UpstreamPathPurpose::Inference,
            }],
            transport: UpstreamTransport::HttpJson,
        }),
        models: vec![],
    }
}

fn registered_plugin(manifest: Manifest) -> gateway_plugin_sdk::client::ComposedPlugin {
    PluginBuilder::from_manifest(manifest)
        .unwrap()
        .frontend_authentication(
            FrontendAuthenticationIdentifier {
                identifier: "fixture".into(),
            },
            |call| async move {
                assert_eq!(call.request.authorization, "fixture");
                assert!(call.payload.is_empty());
                Ok(TypedReply::new(FrontendAuthenticationResult::NotMatched {}))
            },
        )
        .unwrap()
        .on(methods::SCHEDULE_ACCOUNT, |_| async {
            Ok(TypedReply::new(AccountScheduleDecision::Delegate {
                rules: vec![],
            }))
        })
        .unwrap()
        .on(methods::ROUTE_MODEL, |call| async move {
            assert_eq!(call.payload, [0, 255]);
            Ok(TypedReply::new(ModelRouteDecision::Unhandled))
        })
        .unwrap()
        .model_catalog(ModelCatalogRegistrationV2 {
            aliases: vec![],
            models: vec![],
        })
        .unwrap()
        .provider(provider_registration(), |_| async { unreachable!() })
        .unwrap()
        .on(methods::RETRY_DECISION, |_| async {
            Ok(TypedReply::new(RetryDecision::Delegate))
        })
        .unwrap()
        .middleware(|call: MiddlewareCall| async move { call.forward().await })
        .unwrap()
        .upstream_adapter(
            UpstreamAdapterRegistration { adapters: vec![] },
            |_| async { unreachable!() },
        )
        .unwrap()
        .on(methods::OBSERVE, |call| async move {
            assert_eq!(call.request.request_id(), "request");
            assert_eq!(call.payload, [255]);
            Ok(TypedReply::new(Empty {}))
        })
        .unwrap()
        .command_line(command_registration(), |_| async { unreachable!() })
        .unwrap()
        .management(management_registration(), |_| async { unreachable!() })
        .unwrap()
        .on(methods::RECONCILE, |_| async {
            Ok(TypedReply::new(Empty {}))
        })
        .unwrap()
        .build()
        .unwrap()
}

#[tokio::test]
async fn all_extensions_register_together_and_keep_their_special_call_contracts() {
    let manifest = all_extensions();
    let contributes = manifest.contributes.clone();
    let plugin = registered_plugin(manifest);
    let (mut host, task) = start_session(plugin, contributes.clone()).await;
    send_call(
        &mut host,
        1,
        REGISTER_METHOD,
        Stage::Registration,
        json!({}),
        vec![],
    )
    .await;
    let (result, payload) = unwrap_result(receive(&mut host).await, 1);
    assert!(payload.is_empty());
    assert_eq!(
        serde_json::from_value::<Registration>(result)
            .unwrap()
            .contributes,
        contributes
    );
    send_call(
        &mut host,
        3,
        methods::FRONTEND_IDENTIFIER.name(),
        Stage::Registration,
        json!({}),
        vec![],
    )
    .await;
    assert_eq!(
        unwrap_result(receive(&mut host).await, 3),
        (json!({"identifier":"fixture"}), vec![])
    );
    send_call(
        &mut host,
        5,
        methods::FRONTEND_AUTHENTICATE.name(),
        Stage::Authentication,
        json!({}),
        br#"{"authorization":"fixture"}"#.to_vec(),
    )
    .await;
    let (result, payload) = unwrap_result(receive(&mut host).await, 5);
    assert_eq!(result, json!({}));
    assert_eq!(
        serde_json::from_slice::<Value>(&payload).unwrap(),
        json!({"outcome":"not_matched"})
    );
    send_call(
        &mut host,
        7,
        methods::UPSTREAM_ADAPTER_REGISTER.name(),
        Stage::Registration,
        json!({}),
        vec![],
    )
    .await;
    let (result, payload) = unwrap_result(receive(&mut host).await, 7);
    assert_eq!(result, json!({}));
    assert_eq!(
        serde_json::from_slice::<Value>(&payload).unwrap(),
        json!({"adapters":[]})
    );
    let route = json!({"request_id":"request","operation":"generate","protocol":"openai","model":"fixture"});
    send_call(
        &mut host,
        9,
        methods::ROUTE_MODEL.name(),
        Stage::Routing,
        route,
        vec![0, 255],
    )
    .await;
    assert_eq!(
        unwrap_result(receive(&mut host).await, 9).0,
        json!({"decision":"unhandled"})
    );
    send_call(
        &mut host,
        11,
        methods::SCHEDULE_ACCOUNT.name(),
        Stage::Scheduling,
        json!({"request_id":"request","attempt_index":1,"provider":"openai","candidates":[]}),
        vec![],
    )
    .await;
    assert_eq!(
        unwrap_result(receive(&mut host).await, 11).0,
        json!({"decision":"delegate","rules":[]})
    );
    let event = json!({"event":"websocket_response","data":{
        "event_id":"e","request_id":"request","config_revision":1,"operation":"generate","protocol":"openai",
        "provider":"openai","attempt_index":1,"sequence":1,"payload_included":true
    }});
    send_call(
        &mut host,
        13,
        methods::OBSERVE.name(),
        Stage::Observation,
        event,
        vec![255],
    )
    .await;
    assert_eq!(
        unwrap_result(receive(&mut host).await, 13),
        (json!({}), vec![])
    );
    send_call(
        &mut host,
        15,
        methods::RECONCILE.name(),
        Stage::Maintenance,
        json!({}),
        vec![],
    )
    .await;
    assert_eq!(
        unwrap_result(receive(&mut host).await, 15),
        (json!({}), vec![])
    );
    for (id, method, stage) in [
        (17, REGISTER_METHOD, Stage::Management),
        (
            19,
            methods::UPSTREAM_ADAPTER_REGISTER.name(),
            Stage::Upstream,
        ),
        (
            21,
            methods::FRONTEND_IDENTIFIER.name(),
            Stage::Authentication,
        ),
        (23, methods::PROVIDER_REGISTER.name(), Stage::Upstream),
    ] {
        send_call(&mut host, id, method, stage, json!({}), vec![]).await;
        assert_invalid_input(receive(&mut host).await, id);
    }
    shutdown(&mut host, task).await;
}

#[tokio::test]
async fn independent_provider_requires_both_handlers_and_emits_standard_events() {
    use gateway_plugin_sdk::{
        call::model::{CanonicalEvent, ExecutionEvent, FinishReason},
        client::ResponseStream,
    };
    let source = author_manifest(json!({"provider": {}}), json!([]));
    let incomplete = PluginBuilder::from_json(&source)
        .unwrap()
        .on(methods::PROVIDER_REGISTER, |_| async {
            Ok(TypedReply::new(provider_registration()))
        })
        .unwrap()
        .build();
    assert!(matches!(
        incomplete,
        Err(AuthorError::MissingMethod("provider.execute"))
    ));
    let manifest = Manifest::from_author_slice(&source).unwrap();
    let contributes = manifest.contributes.clone();
    let plugin = PluginBuilder::from_manifest(manifest)
        .unwrap()
        .provider(provider_registration(), |call| async move {
            assert_eq!(call.request.provider_id, "p-demo");
            assert_eq!(call.request.operation.as_str(), OperationId::GENERATE);
            assert_eq!(call.request.account_id, "acct");
            assert_eq!(call.request.credential_revision, 9);
            assert_eq!(call.request.authentication_kind, "bearer");
            assert_eq!(call.request.credential.material["token"], "fixture");
            let Some(ProviderPrice::Plugin { configuration }) = call.request.price else {
                panic!("应收到插件计价配置");
            };
            assert_eq!(call.payload, [0, 255]);
            let event = ProviderEvent::new(ExecutionEvent {
                facts: vec![CanonicalEvent::Completed {
                    id: "r".into(),
                    model: Some(call.request.upstream_model),
                    reason: FinishReason::Stop,
                }],
                ..Default::default()
            });
            let event = event.report_cost_usd(configuration["unit"].as_str().unwrap());
            Ok(TypedReply::new(Empty {})
                .with_stream(ResponseStream::from_chunks(vec![event.encode().unwrap()])))
        })
        .unwrap()
        .build()
        .unwrap();
    let (mut host, task) = start_session(plugin, contributes).await;
    send_call(
        &mut host,
        1,
        "provider.register",
        Stage::Registration,
        json!({}),
        vec![],
    )
    .await;
    let (control, payload) = unwrap_result(receive(&mut host).await, 1);
    assert_eq!(control, json!({}));
    assert_eq!(
        serde_json::from_slice::<Value>(&payload).unwrap(),
        serde_json::to_value(provider_registration()).unwrap()
    );
    let request = ProviderRequest {
        provider_id: "p-demo".into(),
        operation: OperationId::new(OperationId::GENERATE).unwrap(),
        upstream_model: "actual".into(),
        client_key_id: "key".into(),
        account_id: "acct".into(),
        credential_revision: 9,
        authentication_kind: "bearer".into(),
        credential: ProviderCredential {
            schema_version: 1,
            material: json!({"token":"fixture"}),
        },
        price: Some(ProviderPrice::Plugin {
            configuration: json!({"unit":"0"}),
        }),
        protocol: "openai".into(),
        client_transport: "http".into(),
        fast_mode: "default".into(),
        request_elapsed_ms: 0,
        headers: vec![],
    }
    .encode(vec![0, 255])
    .unwrap();
    for (id, stage, params, body) in [
        (3, Stage::Registration, json!({}), request.clone()),
        (5, Stage::Upstream, json!({"extra":true}), request.clone()),
        (7, Stage::Upstream, json!({}), vec![1]),
    ] {
        send_call(&mut host, id, "provider.execute", stage, params, body).await;
        assert_invalid_input(receive(&mut host).await, id);
    }
    send_call(
        &mut host,
        9,
        "provider.execute",
        Stage::Upstream,
        json!({}),
        request,
    )
    .await;
    write_frame(
        &mut host.writer,
        &Frame::control(Message::Credit {
            id: 9,
            bytes: 4096,
            frames: 1,
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        unwrap_result(receive(&mut host).await, 9),
        (json!({}), vec![])
    );
    let frame = receive(&mut host).await;
    assert!(matches!(
        frame.message,
        Message::Stream {
            id: 9,
            sequence: 0,
            more: false
        }
    ));
    let event = ProviderEvent::decode(&frame.payload).unwrap();
    assert_eq!(event.cost_usd.as_deref(), Some("0"));
    assert!(matches!(event.event.facts.as_slice(),
        [CanonicalEvent::Completed {model: Some(model), reason:FinishReason::Stop,..}] if model == "actual"));
    assert!(matches!(
        receive(&mut host).await.message,
        Message::End { id: 9, error: None }
    ));
    shutdown(&mut host, task).await;
}

#[tokio::test]
async fn public_callback_requires_public_stage_and_empty_body() {
    use gateway_plugin_sdk::call::management::ManagementCallback;
    let mut registration = management_registration();
    registration.callbacks.push(ManagementCallback {
        path: "login".into(),
        response_content_types: vec!["text/plain".into()],
    });
    let manifest = Manifest::from_author_slice(&author_manifest(
        json!({"management":{"version":2}}),
        json!([]),
    ))
    .unwrap();
    let contributes = manifest.contributes.clone();
    let plugin = PluginBuilder::from_manifest(manifest)
        .unwrap()
        .management(registration, |_| async { unreachable!() })
        .unwrap()
        .on(methods::MANAGEMENT_CALLBACK, |call| async move {
            assert_eq!(call.request.path, "login");
            Ok(TypedReply::new(ManagementResponse {
                status: 200,
                headers: vec![],
                content_type: "text/plain".into(),
            })
            .with_payload(b"accepted".to_vec()))
        })
        .unwrap()
        .build()
        .unwrap();
    let (mut host, task) = start_session(plugin, contributes).await;
    let request = json!({"method":"GET","path":"login","query":"","content_type":null});
    for (id, stage, body) in [
        (1, Stage::Management, vec![]),
        (3, Stage::PublicManagement, vec![1]),
    ] {
        send_call(
            &mut host,
            id,
            methods::MANAGEMENT_CALLBACK.name(),
            stage,
            request.clone(),
            body,
        )
        .await;
        assert_invalid_input(receive(&mut host).await, id);
    }
    send_call(
        &mut host,
        5,
        methods::MANAGEMENT_CALLBACK.name(),
        Stage::PublicManagement,
        request,
        vec![],
    )
    .await;
    assert_eq!(unwrap_result(receive(&mut host).await, 5).1, b"accepted");
    shutdown(&mut host, task).await;
}

#[tokio::test]
async fn upstream_execution_decodes_binary_request_and_requires_a_response_stream() {
    use gateway_plugin_sdk::{
        call::upstream_adapter::{BuiltinProvider, UpstreamAdapterRequest},
        client::ResponseStream,
    };
    let manifest = Manifest::from_author_slice(&author_manifest(
        json!({"upstream_adapter":{"version":5}}),
        json!([]),
    ))
    .unwrap();
    let contributes = manifest.contributes.clone();
    let plugin = PluginBuilder::from_manifest(manifest)
        .unwrap()
        .upstream_adapter(
            UpstreamAdapterRegistration { adapters: vec![] },
            |call| async move {
                assert_eq!(call.request.adapter_id, "fixture");
                let reply = TypedReply::new(Empty {});
                if call.payload.is_empty() {
                    return Ok(reply);
                }
                Ok(reply.with_stream(ResponseStream::from_chunks(vec![call.payload])))
            },
        )
        .unwrap()
        .build()
        .unwrap();
    let (mut host, task) = start_session(plugin, contributes).await;
    let request = UpstreamAdapterRequest {
        adapter_id: "fixture".into(),
        provider: BuiltinProvider::OpenAi,
        upstream_model: "model".into(),
        client_key_id: "key".into(),
        account_id: "acct".into(),
        credential_revision: 3,
        protocol: "openai".into(),
        client_transport: "http".into(),
        fast_mode: "default".into(),
        request_elapsed_ms: 0,
        headers: vec![],
        continuation: None,
    };
    let method = methods::UPSTREAM_ADAPTER_EXECUTE.name();
    send_call(
        &mut host,
        1,
        method,
        Stage::Upstream,
        json!({}),
        request.clone().encode(vec![]).unwrap(),
    )
    .await;
    assert_invalid_input(receive(&mut host).await, 1);
    send_call(
        &mut host,
        3,
        method,
        Stage::Upstream,
        json!({}),
        request.encode(vec![0, 255]).unwrap(),
    )
    .await;
    write_frame(
        &mut host.writer,
        &Frame::control(Message::Credit {
            id: 3,
            bytes: 64,
            frames: 1,
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        unwrap_result(receive(&mut host).await, 3),
        (json!({}), vec![])
    );
    assert!(
        matches!(receive(&mut host).await,Frame{message:Message::Stream{id:3,sequence:0,more:false},payload} if payload==[0,255])
    );
    assert!(matches!(
        receive(&mut host).await.message,
        Message::End { id: 3, error: None }
    ));
    shutdown(&mut host, task).await;
}
