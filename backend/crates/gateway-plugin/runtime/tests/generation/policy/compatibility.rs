//! 验证中间件快速模式设置与运行时故障隔离

use super::*;
use gateway_core::{policy::ClientPolicy, routing::request_settings::RequestSettings};
use serde_json::{Value, json};

#[tokio::test]
async fn middleware_preserves_fast_modes_and_sources() {
    for (mode, expected) in [
        (None, None),
        (None, Some(FastMode::Default)),
        (Some(FastMode::Default), Some(FastMode::Default)),
        (Some(FastMode::Enabled), Some(FastMode::Enabled)),
        (Some(FastMode::Disabled), Some(FastMode::Disabled)),
        (Some(FastMode::Enabled), Some(FastMode::Disabled)),
        (Some(FastMode::Ultrafast), Some(FastMode::Ultrafast)),
        (Some(FastMode::Enabled), Some(FastMode::Ultrafast)),
        (Some(FastMode::Disabled), Some(FastMode::Default)),
        (Some(FastMode::Enabled), None),
    ] {
        let snapshot = gateway_core::routing::RuntimeSnapshot::new(
            ConfigRevision::new(1).unwrap(),
            gateway_core::settings::SettingsValues::new(1, "smart", Default::default(), None, None),
            vec![],
            vec![],
            vec![],
        )
        .unwrap();
        let settings = RequestSettings::new(Arc::new(snapshot)).with_execution(
            &ClientPolicy::new(
                middleware_context(ClientTransport::HttpJson)
                    .client_key_id()
                    .clone(),
                gateway_core::policy::PlaintextClientApiKey::new("fixture-key").unwrap(),
                Arc::new(gateway_core::routing::FrozenAccountScope::new(
                    Arc::default(),
                    gateway_core::routing::ClientRoutingScope::all_accounts(),
                )),
                true,
                Default::default(),
            ),
            Some(60_000),
        );
        let mut seed = settings.execution_values().unwrap();
        seed.fast_mode = mode;
        let settings = settings.replace_execution(&seed, "seed").unwrap();
        let wire = serde_json::to_value(&seed).unwrap();
        let mut updated = wire.clone();
        updated["fast_mode"] = json!(expected);
        let contribution = crate::support::contribution(
            Capability::Middleware,
            vec![Stage::Request],
            vec!["openai".into()],
            vec!["openai".into()],
        );
        let worker = std::fs::read(env!("CARGO_BIN_EXE_gateway-plugin-test-middleware")).unwrap();
        let package = crate::support::package_with_contributions(
            &worker,
            Contributions::from([contribution]),
        );
        let (cache, runtime) = setup_package(
            vec![InstanceFixture {
                id: "fast-settings",
                configuration: json!({
                    "mode":"settings", "expected_settings":wire, "settings":updated,
                    "expected_fast_source": if mode.is_none() { Value::Null } else {
                        json!({"instance_id":"seed", "order":1, "value":mode})
                    },
                }),
                bindings: vec![binding(
                    MIDDLEWARE_CONTRIBUTION,
                    "request",
                    0,
                    PluginFailurePolicy::Reject,
                )],
            }],
            package,
        )
        .await;
        let generation = prepare(&runtime).await;
        let plan = runtime
            .execution_registry()
            .middleware(&generation)
            .unwrap();
        let next = (Downstream {
            calls: Arc::default(),
            closes: Arc::default(),
            reads: Arc::default(),
            error: false,
        })
        .into_next();
        let response = plan
            .handle(
                middleware_context(ClientTransport::HttpJson),
                MiddlewareRequest::new(
                    "openai",
                    middleware_headers(),
                    Bytes::from_static(br#"{"input":"hello"}"#),
                )
                .with_settings(settings),
                gateway_core::middleware::compose(Vec::new(), move |request: MiddlewareRequest| {
                    Box::pin(async move {
                        let settings = request.settings().unwrap();
                        assert_eq!(settings.execution_values().unwrap().fast_mode, expected);
                        assert_eq!(
                            settings.execution_values().unwrap().timeout_ms,
                            Some(60_000)
                        );
                        let sources = settings.inspect();
                        let fast_source = &sources["execution"]["fast_mode"];
                        if mode.is_none() && expected.is_none() {
                            assert!(fast_source.is_null());
                        } else {
                            assert_eq!(
                                fast_source["instance_id"],
                                if mode == expected {
                                    "seed"
                                } else {
                                    "fast-settings"
                                }
                            );
                            assert_eq!(fast_source["value"], json!(expected));
                        }
                        assert!(sources["execution"]["timeout_ms"].is_null());
                        next.run(request).await
                    })
                }),
            )
            .await
            .unwrap();
        let (_, _, _, mut body, _) = response.into_parts();
        while body.next_frame().await.unwrap().is_some() {}
        body.close().await;
        drop(plan);
        drop(generation);
        runtime.shutdown().await;
        super::super::wait_until_empty(cache.path()).await;
    }
}

#[tokio::test]
async fn middleware_failures_preserve_healthy_instances_and_host_availability() {
    use gateway_admin::{
        model::plugins::instances::PluginInstanceRuntimeStatus,
        ports::plugins::{PluginPreparation, PluginRuntimeDiagnostics as _},
    };
    for failure in ["invalid_head", "crash", "business_error"] {
        let declaration = crate::support::contribution(
            Capability::Middleware,
            vec![Stage::Request],
            vec!["openai".into()],
            vec!["openai".into()],
        );
        let (cache, store, runtime) =
            super::super::setup_with_contributions(Contributions::from([declaration])).await;
        {
            let mut snapshot = store.snapshot.lock().unwrap();
            let instance = &mut snapshot.instances[0];
            instance.bindings = vec![binding(
                MIDDLEWARE_CONTRIBUTION,
                "request",
                0,
                PluginFailurePolicy::Reject,
            )];
            instance.bindings[0].models = vec!["public-a".into()];
            instance.configuration = json!({
                "middleware_runtime_failure":failure,
                "middleware_fault_before_next": failure == "business_error",
            });
            let mut healthy = instance.clone();
            healthy.id = "healthy".into();
            healthy.bindings[0].order = 1;
            healthy.bindings[0].models.clear();
            healthy.configuration = json!({});
            snapshot.instances.push(healthy);
        }
        let generation = prepare(&runtime).await;
        assert!(generation.is_ready(), "兼容插件应完成启动");
        let plan = runtime
            .execution_registry()
            .middleware(&generation)
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let dispatch = |plan: &gateway_core::engine::middleware::FrozenMiddlewarePlan,
                        model: &str| {
            let context = middleware_context_for_model(
                ClientTransport::HttpJson,
                (SystemTime::now() + Duration::from_secs(5)).into(),
                model,
            );
            plan.handle(
                context,
                MiddlewareRequest::new(
                    "openai",
                    middleware_headers(),
                    Bytes::from_static(br#"{"input":"hello"}"#),
                ),
                (Downstream {
                    calls: calls.clone(),
                    closes: Arc::default(),
                    reads: Arc::default(),
                    error: false,
                })
                .into_next(),
            )
        };
        for model in ["public-a", "public-a", "healthy-only"] {
            let response = dispatch(&plan, model).await;
            if model == "public-a" {
                match failure {
                    "invalid_head" => {
                        assert!(matches!(response, Err(MiddlewareError::InvalidState)))
                    }
                    _ => assert!(matches!(
                        response,
                        Err(MiddlewareError::Remote {
                            rejected: false,
                            ..
                        })
                    )),
                }
                assert_eq!(calls.load(Ordering::Relaxed), 0);
            } else {
                let (_, _, _, mut body, _) = response.unwrap().into_parts();
                while body.next_frame().await.unwrap().is_some() {}
                body.close().await;
            }
            assert!(generation.can_serve(), "插件错误不能改变宿主服务状态");
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let mut snapshot = store.snapshot.lock().unwrap().clone();
        assert!(snapshot.instances.iter().all(|instance| instance.enabled));
        let diagnostics = runtime
            .runtime_diagnostics(&snapshot, Some(1), Some(&generation))
            .await
            .unwrap();
        assert_eq!(
            diagnostics["healthy"].status,
            PluginInstanceRuntimeStatus::Running
        );
        let failed = &diagnostics["instance-one"];
        if failure != "crash" {
            assert_eq!(failed.status, PluginInstanceRuntimeStatus::Running);
            assert!(generation.is_ready());
        } else {
            assert_eq!(failed.status, PluginInstanceRuntimeStatus::Faulted);
        }
        // 新版本修复故障后，同一个模型应恢复完整中间件链
        snapshot.config_revision = Revision::new(2).unwrap();
        snapshot.instances[0].revision = snapshot.config_revision;
        snapshot.instances[0].configuration = json!({});
        let restored = PluginPreparation::prepare(&runtime, snapshot)
            .await
            .unwrap();
        assert!(restored.is_ready());
        let restored_plan = runtime.execution_registry().middleware(&restored).unwrap();
        let response = dispatch(&restored_plan, "public-a").await.unwrap();
        response.into_parts().3.close().await;
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        drop(restored_plan);
        drop(restored);
        drop(plan);
        drop(generation);
        runtime.shutdown().await;
        super::super::wait_until_empty(cache.path()).await;
    }
}
