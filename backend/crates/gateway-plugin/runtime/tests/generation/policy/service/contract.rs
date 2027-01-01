//! 跨模块行为合同测试

use super::*;

#[test]
fn sdk_preserves_explicit_quota_reset_tolerance() {
    use gateway_core::account::QuotaResetConfig;
    use gateway_plugin_sdk::call::services::settings;

    for minutes in [0, 30] {
        let host = QuotaResetConfig::new([0.0, 1.0, 0.0], minutes).unwrap();
        let wire = serde_json::to_value(host).unwrap();
        assert_eq!(wire["toleranceMinutes"], minutes);
        let sdk: settings::QuotaResetConfig = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(sdk).unwrap(), wire);
    }
}

#[tokio::test]
async fn plugin_error_details_survive_public_service_composition() {
    let Some(environment) = Environment::create().await else {
        return;
    };
    let (runtime, core) = environment
        .plugin(json!({"service":true,"mode":"fault"}))
        .await;
    let admin = environment.bind_admin_accounts(&runtime, &core).await;
    let services = admin.services();
    runtime.bind_services(&services.public_services()).unwrap();
    let error = services
        .public_services()
        .call("settings.load", json!(null))
        .await
        .unwrap_err();
    assert_eq!(error.message, "service plugin fixture error");
    let details = error.details.unwrap();
    assert_eq!(details["code"], "capacity");
    assert_eq!(
        details["details"],
        json!({"opaque":"unfiltered","empty":"","zero":0,"disabled":false,"missing":null})
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn explicit_service_dispatch_composes_once_and_preserves_native_transactions() {
    let Some(environment) = Environment::create().await else {
        return;
    };
    let records = environment.directory.path().join("services.jsonl");
    let (runtime, core) = environment
        .plugin(json!({"service":true,"mode":"rewrite","records":records}))
        .await;
    let admin = environment.bind_admin_accounts(&runtime, &core).await;
    let services = admin.services();
    runtime.bind_services(&services.public_services()).unwrap();

    let original = environment
        .store
        .admin_ports()
        .settings()
        .load_runtime_settings()
        .await
        .unwrap();
    let visible = services.settings().load().await.unwrap();
    assert_eq!(
        visible.values.refresh_margin_seconds,
        original.values.refresh_margin_seconds
    );
    assert_eq!(visible.config_revision, original.config_revision);
    let through_registry = services
        .public_services()
        .call("settings.load", json!(null))
        .await
        .unwrap();
    let typed: gateway_plugin_sdk::call::services::settings::RuntimeSettings =
        serde_json::from_value(through_registry).unwrap();
    assert!(typed.provider_settings.is_empty());
    assert_eq!(typed.refresh_margin_seconds, 4321);
    // 返回层改写不是持久化写入；原 owner 保留真实配置事实
    assert_eq!(
        environment
            .store
            .admin_ports()
            .settings()
            .load_runtime_settings()
            .await
            .unwrap()
            .values
            .refresh_margin_seconds,
        original.values.refresh_margin_seconds
    );

    let mut command = ReplaceRuntimeSettings::from(original);
    command.values.refresh_margin_seconds = 999;
    command
        .values
        .openai_request_settings
        .oauth_guardian_review_model = false;
    command.values.openai_request_settings.request_country =
        gateway_core::settings::OpenAiRequestCountry::Custom {
            country: "CA".into(),
        };
    {
        let field = "openai_request_settings";
        let mut args = serde_json::to_value((mutation(), &command)).unwrap();
        args[1].as_object_mut().unwrap().remove(field);
        assert!(
            services
                .public_services()
                .call("settings.replace", args)
                .await
                .is_err(),
            "{field}"
        );
    }
    let saved = services
        .public_services()
        .call(
            "settings.replace",
            serde_json::to_value((mutation(), command.clone())).unwrap(),
        )
        .await
        .unwrap();
    let saved: gateway_plugin_sdk::call::services::settings::RuntimeSettings =
        serde_json::from_value(saved).unwrap();
    assert_eq!(saved.refresh_margin_seconds, 1234);
    assert!(saved.config_revision.get() > command.expected_revision.get());
    let current = environment
        .store
        .admin_ports()
        .settings()
        .load_runtime_settings()
        .await
        .unwrap();
    assert_eq!(current.values.refresh_margin_seconds, 1234);
    assert!(
        !current
            .values
            .openai_request_settings
            .oauth_guardian_review_model
    );
    assert_eq!(
        current.values.openai_request_settings.request_country,
        command.values.openai_request_settings.request_country
    );
    assert_eq!(
        core.snapshots()
            .snapshot_for_diagnostics()
            .unwrap()
            .revision()
            .get(),
        saved.config_revision.get()
    );
    let error = services
        .settings()
        .replace(&mutation(), command.clone())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), AdminErrorKind::Conflict);
    let error = services
        .public_services()
        .call(
            "settings.replace",
            serde_json::to_value((mutation(), command)).unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, "conflict");
    assert!(!error.message.is_empty());

    // 组合位于主动调用入口；内部 pricing 不重复进入插件链
    let error = services
        .public_services()
        .call(
            "settings.update_pricing",
            serde_json::to_value((
                mutation(),
                gateway_admin::model::pricing::UpdatePricing {
                    provider: "missing-provider".into(),
                    models: vec!["model".into()],
                    change: gateway_admin::model::pricing::PricingChange::Reset,
                },
            ))
            .unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, "invalid");
    let records: Vec<serde_json::Value> = std::fs::read_to_string(&records)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        records
            .iter()
            .filter(|record| record["operation"] == "settings.update_pricing")
            .count(),
        1
    );
    assert!(
        !records
            .iter()
            .any(|record| record["operation"] == "settings.pricing")
    );

    drop(services);
    drop(admin);
    drop(core);
    runtime.shutdown().await;
    environment.close().await;
}

#[tokio::test]
async fn service_middleware_can_recover_a_native_error_without_changing_the_default_service() {
    let Some(environment) = Environment::create().await else {
        return;
    };
    let (runtime, core) = environment
        .plugin(json!({"service":true,"mode":"recover"}))
        .await;
    let admin = environment.bind_admin_accounts(&runtime, &core).await;
    let services = admin.services();
    runtime.bind_services(&services.public_services()).unwrap();
    assert!(
        services
            .settings()
            .preview_client_profile("missing-provider", None)
            .await
            .is_err()
    );
    let recovered = services
        .public_services()
        .call(
            "settings.preview_client_profile",
            json!(["missing-provider", null]),
        )
        .await
        .unwrap();
    assert_eq!(recovered, json!({}));
    assert_eq!(
        services
            .public_services()
            .call("settings.admin_api_key_exists", json!(null))
            .await
            .unwrap(),
        true
    );
    assert!(!services.settings().admin_api_key_exists().await.unwrap());
    assert!(
        !environment
            .store
            .admin_ports()
            .settings()
            .admin_api_key_exists()
            .await
            .unwrap()
    );
    assert!(
        services
            .public_services()
            .call("settings.unknown", json!(null))
            .await
            .is_err()
    );
    drop(services);
    drop(admin);
    drop(core);
    runtime.shutdown().await;
    environment.close().await;
}

#[tokio::test]
async fn cancelling_explicit_service_call_releases_plugin_handler_before_shutdown() {
    let Some(environment) = Environment::create().await else {
        return;
    };
    let records = environment.directory.path().join("blocked.jsonl");
    let (runtime, core) = environment
        .plugin(json!({"service":true,"mode":"block","records":records}))
        .await;
    let admin = environment.bind_admin_accounts(&runtime, &core).await;
    let services = admin.services();
    runtime.bind_services(&services.public_services()).unwrap();
    let registry = services.public_services();
    let task = tokio::spawn(async move { registry.call("settings.load", json!(null)).await });
    let wait_for = |path: std::path::PathBuf| async move {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !path.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("plugin lifecycle signal");
    };
    wait_for(records.clone()).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    wait_for(records.with_extension("closed")).await;
    drop(services);
    drop(admin);
    drop(core);
    runtime.shutdown().await;
    environment.close().await;
}

#[tokio::test]
async fn cli_service_callback_uses_the_same_public_settings_and_plugin_chain() {
    use std::sync::Arc;
    struct Pricing;
    #[async_trait::async_trait]
    impl gateway_admin::ports::pricing::PricingSource for Pricing {
        async fn fetch(
            &self,
            _: &gateway_admin::ports::pricing::PricingSourceScope,
        ) -> Result<gateway_admin::ports::pricing::ExternalPrices, gateway_admin::model::AdminError>
        {
            unreachable!("reading settings does not fetch external pricing")
        }
    }
    let Some(environment) = Environment::create_command().await else {
        return;
    };
    environment.install_plugin(json!({
        "plugin_id":"test.command-source",
        "command_registration":{"commands":[{"name":"settings","description":"Read public settings"}]},
        "command_service_request":{"operation":"settings.load","input":null},
    })).await;
    environment
        .install_plugin(json!({"service":true,"mode":"rewrite"}))
        .await;
    let (runtime, core) = environment.command_plane().await;
    let settings = gateway_admin::initialize_settings(
        environment.store.admin_ports().settings(),
        core.snapshot_control(),
        crate::support::native::admin_registry(),
        Arc::new(Pricing),
    );
    let mut registry = gateway_admin::public_service::Registry::new({
        let snapshots = core.snapshots();
        let middleware = runtime.execution_registry();
        Arc::new(move || middleware.middleware(snapshots.snapshot_for_diagnostics()?.extensions()?))
    });
    registry.register_settings(&settings).unwrap();
    let registry = Arc::new(registry);
    runtime.bind_services(&registry).unwrap();
    let instances = environment
        .store
        .admin_ports()
        .plugins()
        .load_instances()
        .await
        .unwrap();
    let command = instances
        .instances
        .iter()
        .find(|instance| instance.configuration.get("command_registration").is_some())
        .unwrap();
    let commands = runtime.prepare_command_line().await.unwrap();
    let output = commands
        .execute(&command.id, "settings", &[])
        .await
        .unwrap();
    let result: gateway_plugin_sdk::call::services::Response =
        serde_json::from_str(&output.stdout).unwrap();
    let returned: gateway_plugin_sdk::call::services::settings::RuntimeSettings =
        serde_json::from_value(result.unwrap()).unwrap();
    assert_eq!(returned.refresh_margin_seconds, 4321);
    assert_ne!(
        environment
            .store
            .admin_ports()
            .settings()
            .load_runtime_settings()
            .await
            .unwrap()
            .values
            .refresh_margin_seconds,
        4321
    );
    commands.shutdown().await;
    drop(core);
    runtime.shutdown().await;
    environment.close().await;
}

#[tokio::test]
async fn service_chain_preserves_onion_order_parent_scope_and_native_results_without_a_database() {
    use super::super::*;
    use gateway_core::{engine::middleware::service as core, middleware::compose};

    let directory = tempfile::tempdir().unwrap();
    let records = directory.path().join("onion.jsonl");
    let worker = std::fs::read(env!("CARGO_BIN_EXE_gateway-plugin-test-middleware")).unwrap();
    let package = crate::support::package_with_contributions(
        &worker,
        Contributions::from([crate::support::contribution(
            Capability::Middleware,
            vec![Stage::Service],
            vec!["service".into()],
            vec!["service".into()],
        )]),
    );
    let (cache, runtime) = setup_package(
        [("inner", 20), ("ancestor", 0), ("outer", 10)]
            .into_iter()
            .map(|(id, order)| InstanceFixture {
                id,
                configuration: json!({"service":true,"mode":"onion","records":records}),
                bindings: vec![binding(
                    MIDDLEWARE_CONTRIBUTION,
                    "service",
                    order,
                    PluginFailurePolicy::Reject,
                )],
            })
            .collect(),
        package,
    )
    .await;
    let generation = prepare(&runtime).await;
    let plan = runtime
        .execution_registry()
        .middleware(&generation)
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let input = json!({"opaque":[null,false,0,""]});
    for reject in [false, true] {
        let observed = calls.clone();
        let expected_input = input.clone();
        let expected = if reject {
            Err(core::Error {
                kind: "fixture".into(),
                message: "native error".into(),
                details: Some(input.clone()),
            })
        } else {
            Ok(input.clone())
        };
        let result = expected.clone();
        let actual = plan
            .handle_service(
                core::Context {
                    operation: "fixture.echo",
                    request_id: "request".into(),
                    call_id: "child".into(),
                    parent_call_id: Some("parent".into()),
                    cancellation: CancellationToken::new(),
                    extensions: ExtensionCallScope::default()
                        .extending("ancestor".into())
                        .unwrap(),
                    plan: plan.clone(),
                },
                input.clone(),
                compose(Vec::new(), move |input| {
                    Box::pin(async move {
                        observed.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(input, expected_input);
                        result
                    })
                }),
            )
            .await;
        assert_eq!(actual, expected);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let events = std::fs::read_to_string(records)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 8);
    for round in events.as_chunks::<4>().0 {
        let phases = round
            .iter()
            .map(|event| {
                (
                    event["instance"].as_str().unwrap(),
                    event["phase"].as_str().unwrap(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            phases,
            [
                ("outer", "enter"),
                ("inner", "enter"),
                ("inner", "exit"),
                ("outer", "exit")
            ]
        );
        for event in round {
            assert_eq!(event["operation"], "fixture.echo");
            assert_eq!(event["request_id"], "request");
            assert_eq!(event["call_id"], "child");
            assert_eq!(event["parent_call_id"], "parent");
        }
    }
    drop(plan);
    drop(generation);
    runtime.shutdown().await;
    drop(cache);
}

#[tokio::test]
async fn usage_sdk_calls_preserve_exact_counts_and_write_actor() {
    use gateway_admin::model::usage_data::*;
    let Some(environment) = Environment::create().await else {
        return;
    };
    let (runtime, core) = environment
        .plugin(json!({"service":true,"mode":"usage_data"}))
        .await;
    let admin = environment.bind_admin_accounts(&runtime, &core).await;
    let services = admin.services();
    runtime.bind_services(&services.public_services()).unwrap();
    runtime.bind_usage_queries(&services.usage_data()).unwrap();
    environment.refresh_usage_analytics().await;
    assert_eq!(
        services
            .public_services()
            .call("settings.admin_api_key_exists", json!(null))
            .await
            .unwrap(),
        json!(true)
    );
    let row = services
        .usage_data()
        .get_record(GetUsageRecord {
            id: "sdk-usage".into(),
            scope: None,
        })
        .await
        .unwrap();
    assert_eq!(
        row.data.tokens.total_tokens,
        Some(UsageCount(9_007_199_254_740_993))
    );
    assert!(matches!(row.data.cost, UsageCost::Known { .. }));
    let actors = environment.audit_actor_refs("usage.put").await;
    assert!(!actors.is_empty());
    assert!(
        actors
            .iter()
            .all(|actor| actor.starts_with("plugin:test/example:"))
    );

    runtime.shutdown().await;
}

#[tokio::test]
async fn usage_provider_defaults_to_its_instance_and_can_request_all() {
    use gateway_admin::model::plugins::management::PluginManagementRequest;
    use gateway_plugin_sdk::call::services::{CALL_METHOD, usage};
    use serde_json::Value;

    let Some(environment) = Environment::create().await else {
        return;
    };
    let service = |name: &str, input: Value| json!({"method":CALL_METHOD, "params":{"operation":name, "input":input}});
    // 插件写入的内置平台历史记录和无归属贡献不会自动归入该插件实例
    let mut queries = vec![
        service(
            "usage.records.write",
            json!({"changes":[{
                "kind":"put","id":"native","data":{
                    "client_key_ref":"key","provider":"openai","model":"chat","protocol":"openai",
                    "operation":"responses","endpoint":"/v1/responses","client_transport":"http_sse",
                    "started_at_ms":1780272000000_i64,"completed_at_ms":1780272001000_i64,
                    "outcome":"succeeded","tokens":{},"cost":{"kind":"unavailable"}
                }
            }]}),
        ),
        service(
            "usage.aggregates.write",
            json!({"changes":[{
                "kind":"put","aggregate":{
                    "identity":{"bucket_start_ms":1780272000000_i64,"dimensions":{},"key":"external"},
                    "counts":{"request_count":"5"},"costs":{}
                }
            }]}),
        ),
    ];
    for scope in [Value::Null, json!("all")] {
        let filter = json!({"start_ms":1780272000000_i64,"end_ms":1780272002000_i64,"scope":scope});
        queries.extend([
            service("usage.records.get", json!({"id":"native","scope":scope})),
            service("usage.records.list", json!({"filter":filter})),
            service("usage.aggregates.list", json!({"filter":filter})),
            json!({"method":usage::RECORDS_SCAN, "query":{"filter":{"records":filter}}}),
            json!({"method":usage::STATISTICS_QUERY, "query":{
                "filter":{"records":filter},"group_by":"provider_operation"
            }}),
        ]);
    }
    let mut config = crate::generation::provider_config("https://unused.invalid");
    config["data_queries"] = Value::Array(queries);
    let (runtime, core) = environment.plugin(config).await;
    let admin = environment.bind_admin_accounts(&runtime, &core).await;
    let services = admin.services();
    runtime.bind_services(&services.public_services()).unwrap();
    runtime.bind_usage_queries(&services.usage_data()).unwrap();
    environment.refresh_usage_analytics().await;
    let management = services.plugin_management();
    let target = management.views().await.unwrap().remove(0).target;
    let response = management
        .handle(
            &target,
            PluginManagementRequest {
                request_context: None,
                headers: Vec::new(),
                method: "GET".into(),
                path: "facts".into(),
                query: String::new(),
                content_type: None,
                body: Vec::new(),
                request_id: "usage-scopes".into(),
            },
        )
        .await
        .unwrap();
    let results: Vec<Value> = serde_json::from_slice(&response.body).unwrap();
    assert!(results[..2].iter().all(|result| result.get("Ok").is_some()));
    let (own, all) = results[2..].split_at(5);
    assert_eq!(own[0]["Err"]["kind"], "not_found");
    assert_eq!(all[0]["Ok"]["id"], "native");
    for index in [1, 2] {
        assert_eq!(own[index]["Ok"]["items"], json!([]));
        assert_eq!(all[index]["Ok"]["items"].as_array().unwrap().len(), 1);
    }
    assert_eq!(own[3]["batch"]["items"], json!([]));
    assert_eq!(all[3]["batch"]["items"][0]["value"]["id"], "native");
    for (rows, count) in [(own, "0"), (all, "1")] {
        let total = &rows[4]["batch"]["items"][0]["value"];
        assert_eq!(total["metrics"]["contribution_count"], count);
    }
    runtime.shutdown().await;
}

#[tokio::test]
async fn usage_reader_is_released_when_parent_call_is_cancelled() {
    usage_reader_lifecycle("cancel").await;
}

#[tokio::test]
async fn disabled_instance_keeps_inflight_usage_read_until_parent_completion() {
    usage_reader_lifecycle("disable").await;
}

#[tokio::test]
async fn quiescing_instance_releases_inflight_usage_read() {
    usage_reader_lifecycle("quiesce").await;
}
