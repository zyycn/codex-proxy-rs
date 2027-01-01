//! 验证真实插件路由链与请求轨迹的关联、过滤和无效决定归因

use super::*;
use gateway_core::diagnostics::TraceContext;
use serde_json::json;

#[tokio::test]
async fn only_matching_routers_emit_correlated_typed_decisions() {
    let router = |id, order, model: &str, decision| {
        let mut route = binding(
            MODEL_ROUTER_CONTRIBUTION,
            "routing",
            order,
            PluginFailurePolicy::Reject,
        );
        route.models.push(model.to_owned());
        InstanceFixture {
            id,
            configuration: json!({"route_decision":decision}),
            bindings: vec![route],
        }
    };
    let (_cache, runtime) = setup(vec![
        router("first", 0, "public-a", json!({"decision":"unhandled"})),
        router(
            "second",
            1,
            "public-a",
            json!({"decision":"route","model":"private-model"}),
        ),
        router("other", 2, "public-b", json!({"decision":"invalid-secret"})),
    ])
    .await;
    let trace = TraceContext::new("req_trace");
    let context = policy_context(&runtime, prepare(&runtime).await, "req_trace")
        .with_extension_scope(ExtensionCallScope::default().with_trace(trace.clone()));
    for model in ["public-a", "public-b", "unmatched"] {
        let result = context
            .route_model(
                operation(),
                PublicModelId::new(model).unwrap(),
                BTreeSet::from([ProviderKind::new("openai").unwrap()]),
            )
            .await;
        assert_eq!(result.is_err(), model == "public-b");
    }
    let snapshot = trace.snapshot().unwrap();
    let events = snapshot["events"].as_array().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(snapshot["totalEvents"], 6);
    let mut spans = BTreeSet::new();
    for (event, (id, decision)) in events.iter().zip([
        ("first", "unhandled"),
        ("second", "route"),
        ("other", "invalid"),
    ]) {
        assert_eq!(event["stage"], "plugin.call");
        assert_eq!(event["data"]["stage"], "routing");
        assert_eq!(event["data"]["instanceId"], id);
        assert!(event["data"]["requestBytes"].as_u64().unwrap() > 0);
        assert!(spans.insert(event["data"]["spanId"].as_str().unwrap()));
        assert_eq!(event["phases"][0]["stage"], "plugin.decision");
        assert_eq!(event["phases"][0]["sequence"], event["lastSequence"]);
        assert_eq!(event["phases"][0]["data"]["decision"], decision);
    }
    for secret in [
        "private-model",
        "invalid-secret",
        "synthetic",
        "authorization",
        "c2VjcmV0",
    ] {
        assert!(!snapshot.to_string().contains(secret));
    }
}

#[tokio::test]
async fn request_middleware_distinguishes_forwarding_from_a_mapped_stream() {
    for (map_body, decision) in [(false, "pass_through"), (true, "map_stream")] {
        let (_cache, runtime) = setup(vec![InstanceFixture {
            id: "middleware",
            configuration: json!({"middleware_map_body":map_body}),
            bindings: vec![binding(
                MIDDLEWARE_CONTRIBUTION,
                "request",
                0,
                PluginFailurePolicy::Reject,
            )],
        }])
        .await;
        let generation = prepare(&runtime).await;
        let plan = runtime
            .execution_registry()
            .middleware(&generation)
            .unwrap();
        let trace = TraceContext::new("req_middleware");
        let context = MiddlewareContext::new(
            request_target(
                ModelRequestId::new("req_middleware").unwrap(),
                ClientTransport::HttpJson,
                "public-a",
            ),
            MiddlewareAuthority {
                client_key_id: ClientApiKeyId::new("key-middleware").unwrap(),
                account_group_ids: Arc::from([]),
                cancellation: CancellationToken::new(),
                deadline: (SystemTime::now() + Duration::from_secs(5)).into(),
                extension_scope: ExtensionCallScope::default().with_trace(trace.clone()),
                execution_effects: None,
            },
        );
        let response = plan
            .handle(
                context,
                MiddlewareRequest::new(
                    "openai",
                    middleware_headers(),
                    Bytes::from_static(br#"{"input":"hello"}"#),
                ),
                Downstream {
                    calls: Arc::default(),
                    closes: Arc::default(),
                    reads: Arc::default(),
                    error: false,
                }
                .into_next(),
            )
            .await
            .unwrap();
        let mut body = response.into_parts().3;
        while body.next_frame().await.unwrap().is_some() {}
        body.close().await;
        let snapshot = trace.snapshot().unwrap();
        let events = snapshot["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["data"]["outcome"], "streaming");
        assert!(events[0]["data"]["callbacks"].as_u64().unwrap() >= 1);
        let phases = events[0]["phases"].as_array().unwrap();
        assert_eq!(phases.len(), 2);
        assert_eq!(phases[0]["stage"], "plugin.decision");
        assert_eq!(phases[0]["data"]["decision"], decision);
        assert_eq!(phases[1]["stage"], "plugin.stream");
        assert_eq!(phases[1]["data"]["outcome"], "ok");
        assert_eq!(events[0]["count"], 3);
        assert_eq!(snapshot.to_string().matches("spanId").count(), 1);
        assert!(!snapshot.to_string().contains("Bearer private"));
        runtime.shutdown().await;
    }
}
