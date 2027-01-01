//! 验证模型路由和模型中间件对同一组原始请求头应用相同的大小限制

use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::json;

#[tokio::test]
async fn routing_and_middleware_share_raw_header_limits() {
    let (cache, runtime) = setup(vec![InstanceFixture {
        id: "headers",
        configuration: json!({"route_decision":{"decision":"unhandled"}}),
        bindings: vec![
            binding(
                MODEL_ROUTER_CONTRIBUTION,
                "routing",
                0,
                PluginFailurePolicy::Reject,
            ),
            PluginCapabilityBinding {
                models: vec!["public-a".into()],
                ..binding(
                    MIDDLEWARE_CONTRIBUTION,
                    "request",
                    0,
                    PluginFailurePolicy::Reject,
                )
            },
        ],
    }])
    .await;
    let generation = prepare(&runtime).await;
    let middleware = runtime
        .execution_registry()
        .middleware(&generation)
        .unwrap();
    let router = policy_context(&runtime, generation, "req_headers");
    let route = |headers| {
        router.route_model(
            operation_with_headers(headers),
            PublicModelId::new("public-a").unwrap(),
            BTreeSet::from([ProviderKind::new("openai").unwrap()]),
        )
    };

    let limit = 16 * 1024;
    for (name, lengths, accepted) in [
        // 这两个值的 Base64 长度相同，只有填充不同
        ("x".into(), vec![limit], true),
        ("x".into(), vec![limit + 1], false),
        // 重复头的名称每次都计入总量
        ("x".into(), vec![limit - 1; 4], true),
        (
            "x".into(),
            vec![limit - 1, limit - 1, limit - 1, limit],
            false,
        ),
        ("x".repeat(128), vec![0; 128], true),
        ("x".repeat(129), vec![0], false),
        ("x".into(), vec![0; 129], false),
    ] {
        let headers = lengths
            .iter()
            .map(|&size| MiddlewareHeader::new(name.clone(), Bytes::from(vec![b'a'; size])))
            .collect::<Vec<_>>();
        let opaque = headers
            .iter()
            .map(|header| json!([header.name(), BASE64.encode(header.value())]))
            .collect();
        assert_eq!(
            route(opaque).await.is_ok(),
            accepted,
            "route {name} {lengths:?}"
        );

        let request = MiddlewareRequest::new("openai", headers, Bytes::from_static(b"{}"));
        // 未命中模型不会投影插件请求，插件头部预算也不约束原生终端
        for (model, expected) in [("public-a", accepted), ("unbound", true)] {
            let next = TransparencyNext {
                expected: request.clone(),
                status: 200,
                headers: vec![],
                frames: VecDeque::new(),
            };
            let context =
                middleware_context_for_model(ClientTransport::HttpJson, Default::default(), model);
            assert_eq!(middleware.matches_request(&context), model == "public-a");
            let response = middleware
                .handle(context, request.clone(), next.into_next())
                .await;
            assert_eq!(
                response.is_ok(),
                expected,
                "middleware {model} {name} {lengths:?}"
            );
            if let Ok(response) = response {
                response.into_parts().3.close().await;
            }
        }
    }
    // 非标准 Base64 按原文字节计，不让长度估算把超限值误判为合法
    for (size, accepted) in [(limit, true), (limit + 1, false)] {
        let opaque = json!([["x", "?".repeat(size)]]);
        assert_eq!(route(opaque).await.is_ok(), accepted, "opaque {size}");
    }
    drop(router);
    drop(middleware);
    runtime.shutdown().await;
    crate::generation::wait_until_empty(cache.path()).await;
}
