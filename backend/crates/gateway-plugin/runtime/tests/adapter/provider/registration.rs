//! 真实账号授权、插件目录、受管发送及撤下目录贯穿同一个运行中的网关

use crate::support::environment::{Environment, mutation};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use gateway_admin::model::{
    plugin_provider::{
        ChangeProviderGroups, ProviderModel, PublishProviderModels, SaveProviderAccount,
    },
    plugin_resources::PluginResourceOwner,
};
use gateway_core::{
    engine::EngineError,
    engine::execution::{ClientTransport, ExecutionRequestMetadata, StartExecution},
    error::ProviderErrorKind,
    operation::{GenerateRequest, Operation, ProtocolPayload},
    policy::RateLimits,
    routing::PublicModelId,
};
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

#[tokio::test]
async fn published_platform_requires_group_access_and_uses_the_frozen_catalog() {
    let Some(environment) = Environment::create().await else {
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
    config["upstream_callbacks"] = json!([{
        "method":"host.upstream.http.do",
        "params":{"method":"POST","path":"/generate","headers":[["authorization",STANDARD.encode("Bearer local-provider-token")]]},"body":"request"
    }]);
    config["upstream_events"] = json!([
        {"event":{"facts":[{"type":"started","id":"provider-result","model":"chat-v2"}]}},
        {"event":{"facts":[{"type":"usage","usage":{"input_tokens":7,"output_tokens":2}},
        {"type":"completed","id":"provider-result","model":"chat-v2","reason":"stop"}]},"wire":"http"}
    ]);
    let (runtime, core) = environment.plugin(config).await;
    let admin = environment.store.admin_ports();
    let access = gateway_admin::initialize_plugin_resources(
        admin.plugin_resources(),
        core.snapshot_control(),
    );
    runtime.bind_resource_ports(&access).unwrap();
    let proxies = gateway_admin::initialize_plugin_proxies(admin.proxies());
    runtime.bind_proxy_ports(&proxies).unwrap();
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
    let execution = core.execution_service();
    let model = PublicModelId::new("p-team-a/chat").unwrap();
    let visible = |key: &str| {
        let client = execution.authenticate(key).unwrap();
        execution.contains_public_model(&client, &model)
    };
    assert!(!visible(allowed));
    let account = access
        .save_provider_account(
            &owner,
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
            },
            &mutation(),
        )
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
                    account_ids: vec![account.account_id],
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
    environment.release_plugin_accounts(&runtime);
    drop(execution);
    drop(core);
    runtime.shutdown().await;
    environment.close().await;
}

#[tokio::test]
async fn service_without_a_model_or_an_account_charges_the_bound_key_once() {
    use gateway_core::{
        engine::execution::StartProviderExecution,
        operation::{ProviderHttpRequest, RawHttpPayload},
    };

    let Some(mut environment) = Environment::create_command().await else {
        eprintln!("SKIP: plugin integration environment absent");
        return;
    };
    let client_id = "key_service";
    let key = "sk-endpoint-fixture";
    environment.client_key(client_id, key).await;
    environment.seed_client_key_budget(client_id).await;
    let path = "/custom/parse";
    let config = json!({
        "provider_id":"p-service",
        "provider_registration":{
            "provider_id":"p-service","display_name":"Parser","protocol":"service",
            "endpoints":[{"method":"POST","path":path,"operation":"content.parse",
                "price":{"kind":"plugin","configuration":{"unit":"document"}}}]
        },
        "endpoint_results":{"content.parse":{"status":202,"body":"accepted","cost_usd":"0.052"}}
    });
    let (runtime, core) = environment.plugin(config).await;
    environment.store.start_command_line_writes().unwrap();
    let execution = core.execution_service();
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
    let mut started = execution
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
        .unwrap();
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
    drop(execution);
    environment.release_plugin_accounts(&runtime);
    drop(core);
    runtime.shutdown().await;
    environment.close().await;
}
