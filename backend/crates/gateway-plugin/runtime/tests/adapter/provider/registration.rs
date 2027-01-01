//! 插件平台经 Core 授权执行，切代和撤下后从持久化记录核对原始身份、费用与业务数据

use crate::support::environment::{Environment, mutation};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use gateway_admin::model::{
    plugin_provider::{
        ChangeProviderGroups, ProviderModel, PublishProviderModels, SaveProviderAccount,
    },
    plugin_resources::PluginResourceOwner,
    plugins::instances::ConfigurePluginInstance,
    usage_data::{
        GetUsageRecord, ListUsageRecords, ProviderScope, QueryUsageStatistics, UsageCost,
        UsageCostSource, UsageErrorKind, UsageGrouping, UsageOutcome, UsageReadFilter,
        UsageReadItem, UsageReadQuery, UsageRecord, UsageRecordFilter,
    },
};
use gateway_core::{
    engine::EngineError,
    engine::execution::{ClientTransport, ExecutionRequestMetadata, StartExecution},
    error::ProviderErrorKind,
    lifecycle::CancellationToken,
    metering::Decimal,
    operation::{GenerateRequest, Operation, ProtocolPayload},
    policy::RateLimits,
    routing::PublicModelId,
};
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

async fn start_endpoint(
    execution: &dyn gateway_core::engine::execution::ExecutionService,
    key: &str,
    path: &str,
) -> gateway_core::engine::execution::StartedExecution {
    use gateway_core::{
        engine::execution::StartProviderExecution,
        operation::{ProviderHttpRequest, RawHttpPayload},
    };

    assert!(execution.has_endpoint("POST", path, false));
    let client = execution.authenticate(key).unwrap();
    let matched = client
        .snapshot()
        .resolve_endpoint("POST", path, false, None)
        .unwrap();
    let provider = matched.provider.clone();
    let request = ProviderHttpRequest::for_endpoint(
        matched,
        None,
        vec![],
        RawHttpPayload::new("provider-http", bytes::Bytes::from_static(b"document")).unwrap(),
    )
    .unwrap();
    execution
        .start_provider_endpoint(StartProviderExecution {
            client,
            provider,
            upstream_model: None,
            operation: Operation::ProviderHttp(request),
            metadata: ExecutionRequestMetadata {
                protocol: "provider-http".into(),
                endpoint: path.into(),
                transport: ClientTransport::HttpJson,
                stream: false,
                client_ip: None,
                user_agent: None,
                previous_response_id: None,
            },
        })
        .await
        .unwrap()
}

fn assert_plugin_record(
    record: &UsageRecord,
    instance_id: &str,
    operation: &str,
    data: &Value,
    expected_cost: &str,
) {
    assert_eq!(record.provider_origin.as_deref(), Some("plugin"));
    assert_eq!(record.provider_instance_id.as_deref(), Some(instance_id));
    assert_eq!(record.provider_operation.as_deref(), Some(operation));
    assert_eq!(record.provider_observation.as_ref(), Some(data));
    assert_eq!(record.data.outcome, UsageOutcome::Succeeded);
    let UsageCost::Known {
        source: UsageCostSource::Calculated,
        amount,
        currency,
    } = &record.data.cost
    else {
        panic!("successful priced request has no charge")
    };
    assert_eq!(currency, "USD");
    assert_eq!(
        amount.parse::<Decimal>().unwrap().canonical(),
        expected_cost
    );
}

async fn bind_resources(
    environment: &Environment,
    runtime: &gateway_plugin_runtime::PluginRuntime,
    core: &gateway_core::CoreBundle,
) -> (
    std::sync::Arc<dyn gateway_admin::ports::plugin_resources::PluginResourceAccess>,
    PluginResourceOwner,
) {
    let admin = environment.store.admin_ports();
    let access = gateway_admin::initialize_plugin_resources(
        admin.plugin_resources(),
        core.snapshot_control(),
    );
    runtime.bind_resource_ports(&access).unwrap();
    let instance = admin
        .plugins()
        .load_instances()
        .await
        .unwrap()
        .instances
        .pop()
        .unwrap();
    let owner = PluginResourceOwner {
        instance_id: instance.id,
        artifact_sha256: instance.artifact_sha256,
        revision: instance.revision,
    };
    (access, owner)
}

fn test_account() -> SaveProviderAccount {
    SaveProviderAccount {
        resource_key: "first".into(),
        name: "Team A".into(),
        enabled: true,
        authentication_kind: "bearer".into(),
        max_concurrency: 1,
        requests_per_minute: 0,
        proxy_id: None,
        expires_at_ms: None,
        unavailable_until_ms: None,
        expected_revision: None,
        credential: Some(
            json!({"schema_version":1,"material":{"token":"local-provider-token"}})
                .to_string()
                .into(),
        ),
    }
}

#[tokio::test]
async fn cancellation_while_waiting_for_rpc_end_or_binding_charges_each_task_once() {
    let Some(mut environment) = Environment::create_command().await else {
        eprintln!("SKIP: plugin integration environment absent");
        return;
    };
    let native = environment.account(None).await;
    let group = environment.account_group_with_account(&native).await;
    let key = "sk-interrupted-fixture";
    let key_id = "key_interrupted";
    environment
        .client_key_with_limits_and_groups(
            key_id,
            key,
            RateLimits::unlimited(),
            vec![group.clone()],
        )
        .await;
    environment.seed_client_key_budget(key_id).await;
    let response = |id: &str, hold: bool| {
        json!({
            "status":201,"defer":true,"body":id,"cost_usd":"0.125","hold_end":hold,
            "usage":{"input_tokens":7,"output_tokens":2},
            "binding":{"kind":"bind","task_id":id,"ttl_seconds":60}
        })
    };
    let mut config = super::endpoints::config(
        json!([
            {"method":"POST","path":"/tail","operation":"task.tail","account":"schedule",
             "price":{"kind":"plugin","configuration":{}}},
            {"method":"POST","path":"/bind","operation":"task.bind","account":"schedule",
             "price":{"kind":"plugin","configuration":{}}}
        ]),
        json!({"task.tail":response("tail", true), "task.bind":response("bind", false)}),
    );
    let credit = environment.directory.path().join("credit");
    config["stream_credit_marker"] = json!(credit);
    let (runtime, core) = environment.plugin(config).await;
    environment.store.start_command_line_writes().unwrap();
    let (access, owner) = bind_resources(&environment, &runtime, &core).await;
    let account = access
        .save_provider_account(&owner, test_account(), &mutation())
        .await
        .unwrap();
    access
        .change_provider_groups(
            &owner,
            ChangeProviderGroups {
                account_id: account.account_id,
                expected_revision: account.revision,
                group_ids: vec![group.as_str().to_owned()],
            },
            &mutation(),
        )
        .await
        .unwrap();
    let execution = core.execution_service();
    let mut started = start_endpoint(execution.as_ref(), key, "/tail").await;
    // 只有一个分片。首笔 Credit 打开窗口，第二笔证明宿主已经取走 Complete。
    let consumed = async {
        while std::fs::read_to_string(&credit)
            .unwrap_or_default()
            .lines()
            .count()
            < 2
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        result = started.session.next_event() => panic!("response before RPC end: {result:?}"),
        result = tokio::time::timeout(std::time::Duration::from_secs(5), consumed) => result.unwrap(),
    }
    started.session.cancel();
    assert!(matches!(
        started.session.next_event().await,
        Err(EngineError::Cancelled)
    ));
    assert!(started.session.is_finalized());
    started.session.detach_finalize().await;
    // 同一账号只有一个槽位。第二次请求需要复用已经释放的容量。
    let mut waiting = start_endpoint(execution.as_ref(), key, "/bind").await;
    let lock = environment
        .hold_endpoint_binding(waiting.session.next_event())
        .await;
    waiting.session.cancel();
    waiting.session.detach_finalize().await;
    lock.rollback().await.unwrap();
    environment
        .store
        .shutdown_command_line_writes()
        .await
        .unwrap();
    environment.assert_cancelled_endpoint_charges(key_id).await;
    environment.release_plugin_accounts(&runtime);
    drop(execution);
    drop(core);
    runtime.shutdown().await;
    environment.close().await;
}

#[tokio::test]
async fn published_platform_requires_group_access_and_uses_the_frozen_catalog() {
    let Some(mut environment) = Environment::create_command().await else {
        eprintln!("SKIP: plugin integration environment absent");
        return;
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/generate"))
        .and(header("authorization", "Bearer local-provider-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;
    let native = environment.account(None).await;
    let group = environment.account_group_with_account(&native).await;
    let allowed = "sk-provider-group-fixture";
    let unbound = "sk-provider-unbound-fixture";
    environment
        .client_key_with_limits_and_groups(
            "key_provider_group",
            allowed,
            RateLimits::unlimited(),
            vec![group.clone()],
        )
        .await;
    environment
        .client_key("key_provider_unbound", unbound)
        .await;
    environment
        .seed_client_key_budget("key_provider_group")
        .await;
    let mut config = crate::generation::provider_config(&server.uri());
    let path = "/tasks";
    config["provider_registration"]["endpoints"] = json!([{
        "method":"POST","path":path,"operation":"task.create","account":"schedule",
        "price":{"kind":"plugin","configuration":{}}
    }]);
    config["endpoint_results"] = json!({"task.create":{
        "defer":true,"status":201,"body":"job","cost_usd":"0",
        "binding":{"kind":"bind","task_id":"job","ttl_seconds":60}
    }});
    config["upstream_callbacks"] = json!([{
        "method":"host.upstream.http.do",
        "params":{"method":"POST","path":"/generate","headers":[["authorization",STANDARD.encode("Bearer local-provider-token")]]},"body":"request"
    }]);
    let data = json!({"engine":{"region":"test","batch":7}});
    config["upstream_events"] = json!([
        {"event":{"facts":[{"type":"started","id":"provider-result","model":"chat-v2"}]}},
        {"event":{"facts":[{"type":"usage","usage":{"input_tokens":7,"output_tokens":2}},
        {"type":"completed","id":"provider-result","model":"chat-v2","reason":"stop"}]},"wire":"http",
         "observation":{"transport":"http_json"},"provider_data":data}
    ]);
    let (runtime, core) = environment.plugin(config).await;
    environment.store.start_command_line_writes().unwrap();
    let (access, owner) = bind_resources(&environment, &runtime, &core).await;
    let admin = environment.store.admin_ports();
    let proxies = gateway_admin::initialize_plugin_proxies(admin.proxies());
    runtime.bind_proxy_ports(&proxies).unwrap();
    let execution = core.execution_service();
    let model = PublicModelId::new("p-team-a/chat").unwrap();
    let visible = |key: &str| {
        let client = execution.authenticate(key).unwrap();
        execution.contains_public_model(&client, &model)
    };
    assert!(!visible(allowed));
    let account = access
        .save_provider_account(&owner, test_account(), &mutation())
        .await
        .unwrap();
    assert!(!visible(allowed));
    assert!(!visible(unbound));
    access
        .change_provider_groups(
            &owner,
            ChangeProviderGroups {
                account_id: account.account_id.clone(),
                expected_revision: account.revision,
                group_ids: vec![group.as_str().to_owned()],
            },
            &mutation(),
        )
        .await
        .unwrap();
    assert!(visible(allowed));
    assert!(!visible(unbound));
    // 客户端看到任务 ID 的首批事件时，独立的数据库读取就应能找到原账号
    let mut created = start_endpoint(execution.as_ref(), allowed, path).await;
    let batch = created
        .session
        .next_event()
        .await
        .unwrap()
        .unwrap()
        .into_provider_events();
    let binding = access
        .endpoint_account(&owner, "key_provider_group", "job")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(binding.account_id, account.account_id);
    let event = batch.iter().find(|e| e.endpoint_head().is_some()).unwrap();
    assert_eq!(event.endpoint_head().unwrap().0, 201);
    assert_eq!(
        event
            .wire_event()
            .unwrap()
            .raw_http_body_bytes()
            .unwrap()
            .as_ref(),
        b"job"
    );
    created.session.commit_downstream(Some(201)).await.unwrap();
    assert!(created.session.next_event().await.unwrap().is_none());
    created.session.detach_finalize().await;
    let request = |key: &str| StartExecution {
        client: execution.authenticate(key).unwrap(),
        public_model: model.clone(),
        operation: Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(
                "openai",
                json!({"model":model.as_str(),"input":"hello"})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .unwrap(),
        )),
        metadata: ExecutionRequestMetadata {
            protocol: "openai".into(),
            endpoint: "/v1/responses".into(),
            transport: ClientTransport::HttpJson,
            stream: false,
            client_ip: None,
            user_agent: None,
            previous_response_id: None,
        },
    };
    assert!(execution.start(request(unbound)).await.is_err());
    let mut started = execution.start(request(allowed)).await.unwrap();
    started.session.collect_uncommitted().await.unwrap();
    started.session.commit_downstream(Some(200)).await.unwrap();
    started.session.detach_finalize().await;
    // 同一个有限额的 Key 在撤掉价格后不得再次发送，目录仍然可见
    let unpriced = access
        .publish_provider_models(
            &owner,
            PublishProviderModels {
                expected_revision: 0,
                models: vec![ProviderModel {
                    id: "chat".into(),
                    upstream_model: "chat-v2".into(),
                    account_ids: vec![account.account_id.clone()],
                    definition: json!({"operations":["generate"],"features":["tools"],"presentation":{"display_name":"Team Chat"}}),
                }],
            },
            &mutation(),
        )
        .await
        .unwrap();
    assert!(visible(allowed));
    let mut denied = execution.start(request(allowed)).await.unwrap();
    let failure = denied.session.collect_uncommitted().await.unwrap_err();
    assert!(
        matches!(failure, EngineError::Provider(error) if error.kind()==ProviderErrorKind::RequestPolicyDenied)
    );
    denied.session.detach_finalize().await;
    let withdrawn = access
        .publish_provider_models(
            &owner,
            PublishProviderModels {
                expected_revision: unpriced.revision,
                models: vec![],
            },
            &mutation(),
        )
        .await
        .unwrap();
    assert_ne!(withdrawn.revision, 0);
    assert!(!visible(allowed));
    assert!(execution.start(request(allowed)).await.is_err());
    server.verify().await;
    environment
        .store
        .shutdown_command_line_writes()
        .await
        .unwrap();
    let record = admin
        .usage_data()
        .get_record(GetUsageRecord {
            id: started.request_id.as_str().to_owned(),
            scope: Some(ProviderScope::PluginInstance(owner.instance_id.clone())),
        })
        .await
        .unwrap();
    assert_plugin_record(&record, &owner.instance_id, "generate", &data, "0.000011");
    assert_eq!(record.data.provider.as_deref(), Some("p-team-a"));
    assert_eq!(record.data.model.as_deref(), Some("chat-v2"));
    assert_eq!(
        record.data.account_ref.as_deref(),
        Some(account.account_id.as_str())
    );
    assert_eq!(record.client_status_code, Some(200));
    environment.release_plugin_accounts(&runtime);
    drop(execution);
    drop(core);
    runtime.shutdown().await;
    environment.close().await;
}

async fn assert_endpoint_history(
    usage: &dyn gateway_admin::UsageDataService,
    original: &UsageRecord,
    instance_id: &str,
) {
    let request = |scope| GetUsageRecord {
        id: original.id.clone(),
        scope: Some(scope),
    };
    let historical = usage.get_record(request(ProviderScope::All)).await.unwrap();
    assert_eq!(&historical, original);
    let missing = usage
        .get_record(request(ProviderScope::Builtin))
        .await
        .unwrap_err();
    assert_eq!(missing.kind, UsageErrorKind::NotFound);
    let page = |operation: &str| ListUsageRecords {
        filter: UsageRecordFilter {
            start_ms: original.data.started_at_ms,
            end_ms: original.data.started_at_ms + 1,
            scope: Some(ProviderScope::PluginInstance(instance_id.to_owned())),
            provider: None,
            provider_operation: Some(operation.to_owned()),
            client_key_ref: Some(original.data.client_key_ref.clone()),
            model: None,
            account_ref: None,
        },
        cursor: None,
        limit: Some(1),
    };
    let history = usage.list_records(page("content.parse")).await.unwrap();
    assert_eq!(history.items.as_slice(), std::slice::from_ref(original));
    assert!(history.next_cursor.is_none());
    assert!(
        usage
            .list_records(page("content.redact"))
            .await
            .unwrap()
            .items
            .is_empty()
    );
    // 目录已删除，统计仍按请求当时的操作归组，不依赖当前注册表
    let query = UsageReadQuery::Statistics(QueryUsageStatistics {
        filter: UsageReadFilter {
            records: page("content.parse").filter,
            routing_group_ref: None,
        },
        group_by: UsageGrouping::ProviderOperation,
        batch_size: None,
    });
    let mut reader = usage
        .open_read(query, CancellationToken::new())
        .await
        .unwrap();
    let batch = reader.next_batch().await.unwrap();
    reader.close().await;
    assert!(batch.complete);
    let [
        UsageReadItem::Statistics(total),
        UsageReadItem::Statistics(operation),
    ] = batch.items.as_slice()
    else {
        panic!("expected a total and one operation")
    };
    assert!(total.group.is_none());
    assert_eq!(
        operation
            .group
            .as_ref()
            .unwrap()
            .provider_operation
            .as_deref(),
        Some("content.parse")
    );
    assert_eq!(operation.metrics, total.metrics);
    assert_eq!(operation.metrics.native_request_count.get(), 1);
    assert_eq!(operation.metrics.cost_coverage.calculated.get(), 1);
    let [cost] = operation.metrics.costs.as_slice() else {
        panic!("expected one currency")
    };
    assert_eq!(cost.currency, "USD");
    assert_eq!(cost.amount.parse::<Decimal>().unwrap().canonical(), "0.052");
}

#[tokio::test]
async fn service_without_a_model_or_an_account_charges_the_bound_key_once() {
    let Some(mut environment) = Environment::create_command().await else {
        eprintln!("SKIP: plugin integration environment absent");
        return;
    };
    let client_id = "key_service";
    let key = "sk-endpoint-fixture";
    environment.client_key(client_id, key).await;
    environment.seed_client_key_budget(client_id).await;
    let path = "/custom/parse";
    let data = json!({
        "document":{"pages":3,"languages":["zh","en"]},
        "provider_operation":"document.detect"
    });
    let config = json!({
        "provider_id":"p-service",
        "provider_registration":{
            "provider_id":"p-service","display_name":"Parser","protocol":"service",
            "endpoints":[{"method":"POST","path":path,"operation":"content.parse",
                "price":{"kind":"plugin","configuration":{"unit":"document"}}}]
        },
        "endpoint_results":{"content.parse":{
            "status":202,"body":"accepted","cost_usd":"0.052","provider_data":data
        }}
    });
    let (runtime, core) = environment.plugin(config).await;
    let admin = environment.bind_admin_accounts(&runtime, &core).await;
    let services = admin.services();
    let instance = environment
        .store
        .admin_ports()
        .plugins()
        .load_instances()
        .await
        .unwrap()
        .instances
        .remove(0);
    environment.store.start_command_line_writes().unwrap();
    let execution = core.execution_service();
    let mut started = start_endpoint(execution.as_ref(), key, path).await;
    // 同一路径切到另一个操作，旧请求须继续使用开始时的插件实例与声明
    let mut next = instance.configuration;
    next["provider_registration"]["endpoints"][0]["operation"] = json!("content.redact");
    next["endpoint_results"] = json!({"content.redact":{"body":"redacted","cost_usd":"0"}});
    services
        .plugins()
        .configure_instance(
            Some(&instance.id),
            ConfigurePluginInstance {
                expected_revision: Some(instance.revision.get()),
                name: instance.name,
                artifact_sha256: instance.artifact_sha256,
                enabled: true,
                configuration: next,
                secrets: Default::default(),
                bindings: instance.bindings,
                compatibility_confirmation: None,
                creation_id: None,
                replace_instances: vec![],
            },
            &mutation(),
        )
        .await
        .unwrap();
    let new_match = execution
        .authenticate(key)
        .unwrap()
        .snapshot()
        .resolve_endpoint("POST", path, false, None)
        .unwrap();
    assert_eq!(new_match.endpoint.operation, "content.redact");
    let events = started.session.collect_uncommitted().await.unwrap();
    assert_eq!(
        events
            .iter()
            .find_map(|event| event.endpoint_head())
            .unwrap()
            .0,
        202
    );
    let body: Vec<_> = events
        .iter()
        .filter_map(|event| event.wire_event()?.raw_http_body_bytes())
        .flat_map(|chunk| chunk.iter().copied())
        .collect();
    assert_eq!(body, b"accepted");
    started.session.commit_downstream(Some(202)).await.unwrap();
    started.session.detach_finalize().await;
    environment
        .store
        .shutdown_command_line_writes()
        .await
        .unwrap();
    environment.assert_endpoint_charge(client_id).await;
    let usage = services.usage_data();
    let record = usage
        .get_record(GetUsageRecord {
            id: started.request_id.as_str().to_owned(),
            scope: Some(ProviderScope::PluginInstance(instance.id.clone())),
        })
        .await
        .unwrap();
    assert_plugin_record(&record, &instance.id, "content.parse", &data, "0.052");
    assert_eq!(record.data.operation, "provider_http");
    assert_eq!(record.data.provider.as_deref(), Some("p-service"));
    assert_eq!(record.data.client_key_ref, client_id);
    assert_eq!(record.data.endpoint, path);
    assert_eq!(record.client_status_code, Some(202));
    assert!(record.data.model.is_none() && record.data.account_ref.is_none());
    services
        .plugins()
        .disable_instance(&instance.id, &mutation())
        .await
        .unwrap();
    assert!(!execution.has_endpoint("POST", path, false));
    services
        .plugins()
        .delete_instance(&instance.id, &mutation())
        .await
        .unwrap();
    environment.refresh_usage_analytics().await;
    assert_endpoint_history(usage.as_ref(), &record, &instance.id).await;
    drop((usage, services, admin));
    drop(execution);
    drop(core);
    runtime.shutdown().await;
    environment.close().await;
}
