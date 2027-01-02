//! 验证完整快照准备、能力目录与失败实例恢复

use gateway_admin::model::Revision;
use gateway_admin::model::plugins::instances::PluginInstanceRuntimeStatus;
use gateway_admin::ports::plugins::PluginPreparation;
use gateway_core::routing::ConfigRevision;
use gateway_core::routing::extensions::{ExtensionPreparationPort, ExtensionSetReference};
use gateway_plugin_sdk::Capability;
use gateway_plugin_sdk::Contributions;
use gateway_plugin_sdk::Stage;
use serde_json::json;

#[tokio::test]
async fn provider_reuses_its_process_but_freezes_new_accounts_and_catalog_per_revision() {
    let markers = tempfile::tempdir().unwrap();
    let registered = markers.path().join("registrations");
    let mut configuration = super::provider_config("https://example.invalid");
    configuration["provider_registration_marker"] = json!(registered);
    let (_cache, store, runtime, _ports) = super::setup_provider(configuration).await;
    let mut candidate = store.snapshot.lock().unwrap().clone();
    let active = PluginPreparation::prepare(&runtime, candidate.clone())
        .await
        .unwrap();
    assert_eq!(active.providers().len(), 1);
    let platform = &active.providers()[0];
    assert_eq!(platform.plugin_id, crate::support::DEFAULT_PLUGIN_ID);
    assert_eq!(platform.owner, "instance-one");
    assert_eq!(platform.provider.as_str(), "p-team-a");
    let model = &active.models()[0];
    assert_eq!(model.id.as_str(), "p-team-a/chat");
    assert_eq!(platform.models[&model.id].as_str(), "chat-v2");
    assert_eq!(model.accounts.len(), 1);
    assert_eq!(model.accounts.first().unwrap().as_str(), "acct_one");

    // 管理员修改目录只推进全局版本，进程看到的实例配置保持原样
    {
        let mut persisted = store.snapshot.lock().unwrap();
        let data = &mut persisted.instances[0].configuration;
        data["provider_account_ids"] = json!(["acct_two"]);
        data["provider_catalog"] = json!({"revision":1, "models":[
            {"id":"chat","upstream_model":"chat-v3","account_ids":["acct_two"],
             "definition":{"features":[],"presentation":{},"operations":["generate"]}}
        ]});
    }
    candidate.config_revision = Revision::new(2).unwrap();
    let updated = PluginPreparation::prepare(&runtime, candidate.clone())
        .await
        .unwrap();
    assert_eq!(updated.providers()[0].models[&model.id].as_str(), "chat-v3");
    assert_eq!(
        updated.models()[0].accounts.first().unwrap().as_str(),
        "acct_two"
    );
    assert_eq!(updated.models()[0].accounts.len(), 1);

    store.snapshot.lock().unwrap().instances[0].configuration["provider_catalog"] =
        json!({"revision":2, "models":[]});
    candidate.config_revision = Revision::new(3).unwrap();
    let removed = PluginPreparation::prepare(&runtime, candidate)
        .await
        .unwrap();
    assert!(removed.models().is_empty());
    assert!(removed.providers()[0].models.is_empty());
    assert_eq!(active.providers()[0].models[&model.id].as_str(), "chat-v2");
    assert_eq!(model.accounts.first().unwrap().as_str(), "acct_one");
    assert_eq!(
        std::fs::read_to_string(registered).unwrap().lines().count(),
        1
    );
}

#[tokio::test]
async fn provider_publishes_a_large_catalog_with_a_common_account_pool() {
    let (_cache, store, runtime, _ports) =
        super::setup_provider(super::provider_config("https://example.invalid")).await;
    let models = (0..1000)
        .map(|index| json!({
            "id":format!("model-{index}"), "upstream_model":format!("vendor-{index}"),
            "account_ids":[], "definition":{"features":[],"presentation":{},"operations":["generate"]}
        }))
        .collect::<Vec<_>>();
    let accounts = (0..100)
        .map(|index| format!("acct_{index}"))
        .collect::<Vec<_>>();
    let candidate = store.snapshot.lock().unwrap().clone();
    {
        let mut persisted = store.snapshot.lock().unwrap();
        let data = &mut persisted.instances[0].configuration;
        data["provider_account_ids"] = json!(accounts);
        data["provider_catalog"] = json!({"revision":1, "models":models});
    }
    let active = PluginPreparation::prepare(&runtime, candidate)
        .await
        .unwrap();
    assert_eq!(active.models().len(), 1000);
    assert_eq!(active.providers()[0].models.len(), 1000);
    for model in active.models() {
        assert_eq!(model.accounts.len(), 100);
        assert!(model.accounts.iter().any(|id| id.as_str() == "acct_99"));
    }
}

#[tokio::test]
async fn provider_rejects_duplicate_id_and_keeps_same_named_models_of_other_instances_separate() {
    let (_cache, store, runtime, _ports) =
        super::setup_provider(super::provider_config("https://example.invalid")).await;
    let mut snapshot = store.snapshot.lock().unwrap().clone();
    let mut other = snapshot.instances[0].clone();
    other.id = "instance-two".into();
    other.name = "Other".into();
    other.configuration["provider_account_ids"] = json!(["acct_two"]);
    snapshot.instances.push(other);
    *store.snapshot.lock().unwrap() = snapshot.clone();
    let error = PluginPreparation::prepare(&runtime, snapshot.clone())
        .await
        .unwrap_err();
    assert_eq!(
        error.problem().type_uri,
        "/problems/runtime/duplicate-provider"
    );

    let second = &mut snapshot.instances[1].configuration;
    second["provider_id"] = json!("p-team-b");
    second["provider_registration"]["provider_id"] = json!("p-team-b");
    *store.snapshot.lock().unwrap() = snapshot.clone();
    let active = PluginPreparation::prepare(&runtime, snapshot.clone())
        .await
        .unwrap();
    assert_eq!(active.providers().len(), 2);
    assert_eq!(
        active.providers()[0].plugin_id,
        active.providers()[1].plugin_id
    );
    assert_eq!(active.providers()[1].owner, "instance-two");
    assert_eq!(active.models().len(), 2);
    for (index, name, account) in [
        (0, "p-team-a/chat", "acct_one"),
        (1, "p-team-b/chat", "acct_two"),
    ] {
        let model = &active.models()[index];
        assert_eq!(model.id.as_str(), name);
        assert_eq!(model.accounts.first().unwrap().as_str(), account);
        assert_eq!(model.accounts.len(), 1);
        assert_eq!(
            active.providers()[index].models[&model.id].as_str(),
            "chat-v2"
        );
    }

    snapshot.config_revision = Revision::new(2).unwrap();
    snapshot.instances[0].revision = snapshot.config_revision;
    snapshot.instances[0].configuration["startup"] = "fail".into();
    *store.snapshot.lock().unwrap() = snapshot;
    let recovered = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(2).unwrap())
        .await
        .unwrap();
    assert_eq!(recovered.providers().len(), 1);
    assert_eq!(recovered.models().len(), 1);
    assert_eq!(recovered.models()[0].id.as_str(), "p-team-b/chat");
    assert!(active.is_ready());
}

#[tokio::test]
async fn provider_exit_during_execution_releases_capacity_and_leaves_its_peer_runnable() {
    assert_exit_isolated(false).await;
}

#[tokio::test]
async fn provider_exit_after_visible_output_ends_the_stream_without_replay() {
    assert_exit_isolated(true).await;
}

async fn assert_exit_isolated(after_output: bool) {
    use crate::adapter::provider::execute_in_generation;
    use futures::StreamExt as _;
    use gateway_core::event::GatewayEvent;

    let markers = tempfile::tempdir().unwrap();
    let calls = markers.path().join("executions");
    let exit = markers.path().join("exit");
    let mut configuration = super::provider_config("https://example.invalid");
    configuration["provider_registration"]["upstream"] = json!(null);
    configuration["upstream_marker"] = json!(calls);
    configuration["upstream_events"] = json!([
        {"event":{"facts":[{"type":"started","id":"response-one","model":"chat-v2"}]}},
        {"event":{"facts":[{"type":"completed","id":"response-one","model":"chat-v2","reason":"stop"}]}}
    ]);
    let (_cache, store, runtime, ports) = super::setup_provider_pool(configuration, 2).await;
    {
        let mut snapshot = store.snapshot.lock().unwrap();
        let first = &mut snapshot.instances[0];
        let mut other = first.clone();
        let accounts = first.configuration["provider_account_ids"].clone();
        first.configuration["provider_account_ids"] = json!([accounts[0]]);
        if after_output {
            first.configuration["upstream_events"][1] = json!({"event":{"facts":[
                {"type":"content_added","index":0,"kind":"text"},
                {"type":"text_delta","index":0,"text":"partial"}
            ]}});
            first.configuration["provider_exit_after_events"] = json!(exit);
        } else {
            first.configuration["provider_exit_on_execute"] = json!(true);
        }
        other.id = "instance-two".into();
        other.name = "Other".into();
        other.configuration["provider_account_ids"] = json!([accounts[1]]);
        other.configuration["provider_id"] = json!("p-team-b");
        other.configuration["provider_registration"]["provider_id"] = json!("p-team-b");
        snapshot.instances.push(other);
    }
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let mut failed = execute_in_generation(&runtime, generation.clone(), "p-team-a")
        .await
        .unwrap();
    assert_eq!(ports.active_leases(), 1);
    if after_output {
        assert!(matches!(
            failed.next().await.unwrap().unwrap().canonical_facts(),
            [GatewayEvent::Started(_)]
        ));
        let output = failed.next().await.unwrap().unwrap();
        assert!(matches!(output.canonical_facts(),
            [GatewayEvent::ContentAdded(_), GatewayEvent::TextDelta(delta)] if delta.text == "partial"));
        std::fs::write(exit, []).unwrap();
    }
    let failure = tokio::time::timeout(std::time::Duration::from_secs(5), failed.next())
        .await
        .expect("插件退出后应及时结束当前请求")
        .unwrap();
    assert!(matches!(failure, Err(error) if !error.replay_is_safe()));
    assert!(failed.next().await.is_none());
    drop(failed);
    assert_eq!(ports.active_leases(), 0);
    super::wait_until_unready(&generation).await;
    assert!(generation.can_serve());

    // 复用同一发布代次，验证不需要重启宿主或重新准备健康实例
    let mut healthy = execute_in_generation(&runtime, generation, "p-team-b")
        .await
        .unwrap();
    assert_eq!(ports.active_leases(), 1);
    let mut completed = false;
    while let Some(event) = healthy.next().await {
        completed |= event
            .unwrap()
            .canonical_facts()
            .iter()
            .any(|fact| matches!(fact, GatewayEvent::Completed(_)));
    }
    assert!(completed);
    assert_eq!(ports.active_leases(), 0);
    let entries: Vec<serde_json::Value> = std::fs::read_to_string(calls)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["provider"], "p-team-a");
    assert_eq!(entries[1]["provider"], "p-team-b");
    assert_ne!(entries[0]["account"], entries[1]["account"]);
    runtime.shutdown().await;
}

#[tokio::test]
async fn provider_cold_start_checks_authentication_kinds_without_reading_credentials() {
    let mut config = super::provider_config("https://example.invalid");
    config["stored_authentication_kind"] = json!("x-api-key");
    let (_cache, store, runtime, ports) = super::setup_provider(config).await;
    let failed = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    assert!(failed.providers().is_empty());
    assert!(failed.models().is_empty());
    {
        let mut snapshot = store.snapshot.lock().unwrap();
        snapshot.config_revision = Revision::new(2).unwrap();
        snapshot.instances[0].configuration["stored_authentication_kind"] = json!("bearer");
    }
    let recovered = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(2).unwrap())
        .await
        .unwrap();
    assert_eq!(recovered.providers().len(), 1);
    assert_eq!(recovered.models()[0].id.as_str(), "p-team-a/chat");
    assert_eq!(
        ports
            .credential_reads
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn provider_accepts_a_managed_http_base_path_without_declared_routes() {
    let mut config = super::provider_config("http://example.invalid/vendor/api/");
    config["provider_registration"]["upstream"]["paths"] = json!([]);
    let (_cache, store, runtime, _ports) = super::setup_provider(config).await;
    let snapshot = store.snapshot.lock().unwrap().clone();
    let active = PluginPreparation::prepare(&runtime, snapshot)
        .await
        .unwrap();
    assert_eq!(active.providers()[0].provider.as_str(), "p-team-a");
    assert_eq!(active.models()[0].id.as_str(), "p-team-a/chat");
}

#[tokio::test]
async fn provider_publishes_custom_protocol_operations_and_pricing_without_a_managed_origin() {
    use gateway_core::{
        operation::{Feature, OperationKind},
        routing::{ModelCapabilities, SupportLevel},
    };

    let mut config = super::provider_config("https://example.invalid");
    let registration = &mut config["provider_registration"];
    registration.as_object_mut().unwrap().remove("upstream");
    registration["protocol"] = json!("vendor-v2");
    registration["authentication_kinds"] = json!(["vendor-signature"]);
    let model = &mut registration["models"][0];
    model["id"] = json!("实验室/chat");
    model["operations"] = json!(["generate", "generate_image", "search", "count_tokens"]);
    model["features"] = json!(["tools", "vision", "reasoning", "json_schema"]);
    model["price"] = json!({"kind":"plugin","configuration":{"per_request":"0.125"}});
    config["stored_authentication_kind"] = json!("vendor-signature");
    let (_cache, store, runtime, _ports) = super::setup_provider(config).await;
    let snapshot = store.snapshot.lock().unwrap().clone();
    let active = PluginPreparation::prepare(&runtime, snapshot)
        .await
        .unwrap();
    assert_eq!(active.models().len(), 1);
    let model = &active.models()[0];
    assert_eq!(model.protocol, "vendor-v2");
    assert_eq!(model.id.as_str(), "p-team-a/实验室/chat");
    let expected = ModelCapabilities::new(
        [
            OperationKind::Generate,
            OperationKind::GenerateImage,
            OperationKind::Search,
            OperationKind::CountTokens,
        ]
        .into(),
        None,
    )
    .with_feature(Feature::Tools, SupportLevel::Native)
    .with_feature(Feature::Vision, SupportLevel::Native)
    .with_feature(Feature::Reasoning, SupportLevel::Native)
    .with_feature(Feature::JsonSchema, SupportLevel::Native)
    .with_endpoint_operations(
        ["generate", "generate_image", "search", "count_tokens"].map(String::from),
    );
    assert_eq!(model.capabilities, expected);
}

#[tokio::test]
async fn provider_rejects_invalid_registration_without_replacing_the_active_generation() {
    let mut configuration = super::provider_config("https://example.invalid");
    configuration["stored_authentication_kind"] = json!("bearer");
    let (_cache, store, runtime, _ports) = super::setup_provider(configuration).await;
    let snapshot = store.snapshot.lock().unwrap().clone();
    let active = PluginPreparation::prepare(&runtime, snapshot.clone())
        .await
        .unwrap();
    for (field, value) in [
        ("/provider_id", json!("p-team-b")),
        ("/upstream/base_url", json!("file:///local")),
        ("/protocol", json!("")),
        ("/protocol", json!("a".repeat(65))),
        ("/authentication_kinds", json!([])),
        ("/authentication_kinds", json!(["a".repeat(129)])),
        ("/authentication_kinds", json!(["bearer", "bearer"])),
        ("/authentication_kinds", json!(["x-api-key"])),
        ("/models/0/id", json!("other\nchat")),
        ("/models/0/operations", json!([])),
        ("/models/0/operations", json!(["generate", "generate"])),
        ("/models/0/account_ids", json!(["acct_other"])),
        ("/models/0/price/input_per_million", json!("invalid")),
    ] {
        let mut candidate = snapshot.clone();
        candidate.config_revision = Revision::new(2).unwrap();
        candidate.instances[0].revision = candidate.config_revision;
        let registration = &mut candidate.instances[0].configuration["provider_registration"];
        *registration.pointer_mut(field).unwrap() = value;
        let error = PluginPreparation::prepare(&runtime, candidate)
            .await
            .unwrap_err();
        assert_eq!(
            error.kind(),
            gateway_admin::model::AdminErrorKind::Invalid,
            "{field}"
        );
        assert!(active.is_ready());
    }
    let mut candidate = snapshot;
    candidate.config_revision = Revision::new(2).unwrap();
    candidate.instances[0].revision = candidate.config_revision;
    let config = &mut candidate.instances[0].configuration;
    config["provider_id"] = json!("openai");
    config["provider_registration"]["provider_id"] = json!("openai");
    let error = PluginPreparation::prepare(&runtime, candidate)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), gateway_admin::model::AdminErrorKind::Invalid);
    assert_eq!(active.models()[0].id.as_str(), "p-team-a/chat");
}

// 故障时同名原生模型不能接管流量，停用插件后才解除保留
fn assert_catalog_isolated(
    active: &ExtensionSetReference,
    failed: ExtensionSetReference,
    disabled: &ExtensionSetReference,
    names: &[&str],
) {
    use gateway_core::{
        routing::{
            ModelCapabilities, ProviderKind, ProviderModel, PublicModelId, RuntimeSnapshot,
            UpstreamModelId,
        },
        runtime::RuntimeSnapshotHandle,
        settings::SettingsValues,
    };
    let provider = ProviderKind::new("openai").unwrap();
    let snapshot = |revision, set| {
        let models = names
            .iter()
            .copied()
            .chain(["other"])
            .map(|name| {
                ProviderModel::new(
                    provider.clone(),
                    UpstreamModelId::new(name).unwrap(),
                    ModelCapabilities::new(Default::default(), None),
                )
            })
            .collect();
        RuntimeSnapshot::new(
            ConfigRevision::new(revision).unwrap(),
            SettingsValues::new(1, "smart", Default::default(), None, None),
            vec![provider.clone()],
            models,
            vec![],
        )
        .unwrap()
        .with_extensions(Some(set))
    };
    let published = RuntimeSnapshotHandle::new(snapshot(1, active.clone()));
    let other = PublicModelId::new("other").unwrap();
    for revision in [2, 3] {
        published.publish(snapshot(revision, failed.clone()));
        let current = published.acquire().unwrap();
        assert_eq!(
            current.public_models_for_provider(&provider),
            std::slice::from_ref(&other)
        );
        for name in names {
            assert!(!current.contains_public_model_for_provider(
                &PublicModelId::new(*name).unwrap(),
                &provider
            ));
        }
    }
    published.publish(snapshot(4, disabled.clone()));
    assert_eq!(
        published.acquire().unwrap().public_models().len(),
        names.len() + 1
    );
    // 在途请求仍持有 active，已停用的旧目录不能再影响后来的发布
    published.publish(snapshot(5, failed));
    assert_eq!(
        published.acquire().unwrap().public_models().len(),
        names.len() + 1
    );
}

#[tokio::test]
async fn adapted_catalog_freezes_adapter_accounts_and_preserves_the_active_generation() {
    use gateway_admin::model::plugins::instances::{PluginCapabilityBinding, PluginFailurePolicy};
    let catalog = crate::support::contribution(
        Capability::ModelCatalog,
        vec![Stage::Registration],
        vec![],
        vec![],
    );
    let adapter = crate::support::contribution(
        Capability::UpstreamAdapter,
        vec![Stage::Upstream],
        vec!["openai".into()],
        vec!["openai".into()],
    );
    let (cache, store, runtime) =
        super::setup_with_contributions(Contributions::from([catalog, adapter])).await;
    let mut snapshot = store.snapshot.lock().unwrap().clone();
    snapshot.instances[0].bindings = vec![PluginCapabilityBinding {
        contribution: "test.example.upstreamAdapter".into(),
        stage: "upstream".into(),
        order: 0,
        failure_policy: PluginFailurePolicy::Reject,
        client_key_ids: vec![],
        account_group_ids: vec![],
        provider_ids: vec!["openai".into()],
        models: vec!["shared-model".into()],
        event: None,
        identity_bindings: vec![],
    }];
    snapshot.instances[0].configuration = serde_json::json!({
        "upstream_registration":{"adapters":[{
            "id":"example","provider":"openai","base_url":"https://example.invalid/",
            "paths":[{"path":"responses","purpose":"inference"}], "authentication_kinds":["oauth"],
            "account_ids":["acct_b"], "models":["shared-model"], "transport":"http_sse","protocol":"openai"
        }]},
        "model_catalog":{"aliases":[{"id":"native-alias","provider":"openai","model":"native-model"}],"models":[{
            "id":"shared-model","adapter_id":"example","features":["tools"],"presentation":{"display_name":"Shared"}
        }]}
    });
    *store.snapshot.lock().unwrap() = snapshot.clone();
    let active = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    assert_eq!(active.models().len(), 1);
    assert_eq!(active.models()[0].protocol, "openai");
    assert_eq!(
        active.models()[0].accounts.iter().next().unwrap().as_str(),
        "acct_b"
    );
    assert_eq!(active.model_aliases().len(), 1);
    assert_eq!(active.model_aliases()[0].id.as_str(), "native-alias");
    assert!(!active.models()[0].presentation.reasoning_summary());
    for summary in [None, Some(false), Some(true)] {
        let mut candidate = snapshot.clone();
        candidate.config_revision = Revision::new(2).unwrap();
        candidate.instances[0].revision = candidate.config_revision;
        let mut presentation = serde_json::json!({
            "display_name":"Shared", "default_reasoning_effort":"low",
            "supported_reasoning_efforts":["low","high"]
        });
        if let Some(summary) = summary {
            presentation["reasoning_summary"] = summary.into();
        }
        candidate.instances[0].configuration["model_catalog"]["models"][0]["presentation"] =
            presentation;
        let prepared = PluginPreparation::prepare(&runtime, candidate)
            .await
            .unwrap();
        let presentation = &prepared.models()[0].presentation;
        assert_eq!(presentation.default_reasoning_effort(), Some("low"));
        assert_eq!(presentation.supported_reasoning_efforts(), ["low", "high"]);
        assert_eq!(presentation.reasoning_summary(), summary.unwrap_or(false));
        assert!(active.is_ready());
    }
    for scenario in ["accounts", "model", "binding", "key", "group"] {
        let mut invalid = snapshot.clone();
        invalid.config_revision = Revision::new(2).unwrap();
        invalid.instances[0].revision = invalid.config_revision;
        let instance = &mut invalid.instances[0];
        match scenario {
            "accounts" => {
                instance.configuration["upstream_registration"]["adapters"][0]["account_ids"] =
                    serde_json::json!([])
            }
            "model" => {
                instance.configuration["upstream_registration"]["adapters"][0]["models"] =
                    serde_json::json!(["other"])
            }
            "binding" => instance.bindings[0].models = vec!["other".into()],
            "key" => instance.bindings[0].client_key_ids = vec!["key_one".into()],
            "group" => {
                instance.bindings[0].account_group_ids =
                    vec!["grp_0123456789abcdef0123456789abcdef".into()]
            }
            _ => unreachable!(),
        }
        let error = PluginPreparation::prepare(&runtime, invalid)
            .await
            .unwrap_err();
        assert_eq!(
            error.problem().type_uri,
            "/problems/runtime/static-adapter-required",
            "{scenario}"
        );
        assert!(active.is_ready());
    }
    for conflict in [
        None,
        Some("accounts"),
        Some("presentation"),
        Some("features"),
        Some("alias"),
    ] {
        let mut candidate = snapshot.clone();
        candidate.config_revision = Revision::new(2).unwrap();
        candidate.instances[0].revision = candidate.config_revision;
        let config = &mut candidate.instances[0].configuration;
        let mut adapter = config["upstream_registration"]["adapters"][0].clone();
        adapter["id"] = "second".into();
        adapter["account_ids"] = serde_json::json!([if conflict == Some("accounts") {
            "acct_b"
        } else {
            "acct_a"
        }]);
        config["upstream_registration"]["adapters"]
            .as_array_mut()
            .unwrap()
            .push(adapter);
        let mut model = config["model_catalog"]["models"][0].clone();
        model["adapter_id"] = "second".into();
        if conflict.is_none() {
            config["upstream_registration"]["adapters"][1]["protocol"] = "anthropic".into();
        }
        if conflict == Some("presentation") {
            model["presentation"]["display_name"] = "Other".into();
        }
        if conflict == Some("features") {
            model["features"] = serde_json::json!([]);
        }
        config["model_catalog"]["models"]
            .as_array_mut()
            .unwrap()
            .push(model);
        if conflict == Some("alias") {
            config["model_catalog"]["aliases"] =
                serde_json::json!([{"id":"shared-model","provider":"openai","model":"target"}]);
        }
        let result = PluginPreparation::prepare(&runtime, candidate).await;
        if conflict.is_some() {
            assert_eq!(
                result.unwrap_err().problem().type_uri,
                "/problems/runtime/adapted-catalog-conflict"
            );
        } else {
            let prepared = result.unwrap();
            assert_eq!(prepared.models().len(), 2);
            assert!(
                prepared.models()[0]
                    .accounts
                    .is_disjoint(&prepared.models()[1].accounts)
            );
        }
        assert!(active.is_ready());
    }
    snapshot.config_revision = Revision::new(2).unwrap();
    snapshot.instances[0].revision = snapshot.config_revision;
    snapshot.instances[0].configuration = serde_json::json!({"startup":"fail"});
    *store.snapshot.lock().unwrap() = snapshot.clone();
    assert!(
        PluginPreparation::prepare(&runtime, snapshot.clone())
            .await
            .is_err()
    );
    let failed = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(2).unwrap())
        .await
        .unwrap();
    snapshot.instances[0].enabled = false;
    *store.snapshot.lock().unwrap() = snapshot;
    let disabled = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(2).unwrap())
        .await
        .unwrap();
    assert_catalog_isolated(
        &active,
        failed,
        &disabled,
        &["native-alias", "shared-model"],
    );
    assert!(disabled.models().is_empty());
    assert_eq!(active.models().len(), 1);
    drop(disabled);
    drop(active);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn adapted_catalog_requires_its_registered_adapter() {
    let catalog = crate::support::contribution(
        Capability::ModelCatalog,
        vec![Stage::Registration],
        vec![],
        vec![],
    );
    let (cache, store, runtime) =
        super::setup_with_contributions(Contributions::from([catalog])).await;
    let mut snapshot = store.snapshot.lock().unwrap().clone();
    snapshot.instances[0].configuration = serde_json::json!({
        "model_catalog": {"aliases":[], "models":[{
            "id":"shared-model", "adapter_id":"missing", "features":[],
            "max_output_tokens":null, "presentation":{}
        }]}
    });
    let error = PluginPreparation::prepare(&runtime, snapshot)
        .await
        .unwrap_err();
    assert_eq!(
        error.problem().type_uri,
        "/problems/runtime/static-adapter-required"
    );
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn initial_registration_http_uses_the_prepared_settings_without_a_publication() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    for limit in [63, 64] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(u64::from(limit == 64))
            .mount(&server)
            .await;
        let (cache, store, runtime) =
            super::setup_with_contributions(Contributions::from([crate::support::contribution(
                Capability::ModelCatalog,
                vec![Stage::Registration],
                vec![],
                vec![],
            )]))
            .await;
        store.snapshot.lock().unwrap().instances[0].configuration = serde_json::json!({
            "registration_http": {"params": {"method":"POST", "url":server.uri(), "headers":[]}, "body":"x".repeat(64)},
            "model_catalog":{"aliases":[{"id":"fixture-alias","provider":"openai","model":"fixture-upstream"}],"models":[]}
        });
        let prepared = ExtensionPreparationPort::prepare_with_request_body_limit(
            &runtime,
            ConfigRevision::new(1).unwrap(),
            limit,
        )
        .await
        .unwrap();
        assert_eq!(prepared.model_aliases().len(), usize::from(limit == 64));
        drop(prepared);
        runtime.shutdown().await;
        super::wait_until_empty(cache.path()).await;
    }
}

#[tokio::test]
async fn model_catalog_is_frozen_without_entering_the_request_chain() {
    let (cache, store, runtime) =
        super::setup_with_contributions(Contributions::from([crate::support::contribution(
            Capability::ModelCatalog,
            vec![Stage::Registration],
            vec![],
            vec![],
        )]))
        .await;
    store.snapshot.lock().unwrap().instances[0].configuration = serde_json::json!({
        "model_catalog": {"aliases": [{"id": "my-model", "provider": "openai", "model": "upstream-model"}], "models": []}
    });
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    assert_eq!(generation.model_aliases().len(), 1);
    assert_eq!(generation.model_aliases()[0].id.as_str(), "my-model");
    assert_eq!(
        generation.model_aliases()[0].target.as_str(),
        "upstream-model"
    );
    assert!(runtime.policy_registry().resolve(&generation).is_none());
    assert!(
        runtime
            .execution_registry()
            .middleware(&generation)
            .is_none()
    );
    let reused = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    assert_eq!(reused.id(), generation.id());
    assert_eq!(reused.model_aliases(), generation.model_aliases());
    {
        let mut snapshot = store.snapshot.lock().unwrap();
        snapshot.config_revision = Revision::new(2).unwrap();
        snapshot.instances[0].revision = Revision::new(2).unwrap();
        snapshot.instances[0].configuration = serde_json::json!({"startup":"fail"});
    }
    let failed = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(2).unwrap())
        .await
        .unwrap();
    assert!(generation.is_ready());
    assert_eq!(generation.model_aliases()[0].id.as_str(), "my-model");
    {
        let mut snapshot = store.snapshot.lock().unwrap();
        snapshot.config_revision = Revision::new(2).unwrap();
        snapshot.instances[0].enabled = false;
    }
    let disabled = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(2).unwrap())
        .await
        .unwrap();
    assert_catalog_isolated(&generation, failed, &disabled, &["my-model"]);
    assert!(disabled.model_aliases().is_empty());
    assert_eq!(generation.model_aliases().len(), 1);
    drop(disabled);
    drop(reused);
    drop(generation);
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn model_catalog_prepares_plugin_aliases_without_semantic_validation() {
    for aliases in [
        serde_json::json!([{"id":"alias","provider":"custom","model":"target"}]),
        serde_json::json!([{"id":"alias","provider":"openai","model":"alias"}]),
        serde_json::json!([
            {"id":"alias","provider":"openai","model":"target"},
            {"id":"alias","provider":"xai","model":"target"}
        ]),
        serde_json::json!([{"id":"alias","provider":"openai","model":"target","capabilities":[]}]),
    ] {
        let (cache, store, runtime) =
            super::setup_with_contributions(Contributions::from([crate::support::contribution(
                Capability::ModelCatalog,
                vec![Stage::Registration],
                vec![],
                vec![],
            )]))
            .await;
        let mut snapshot = store.snapshot.lock().unwrap().clone();
        snapshot.instances[0].configuration =
            serde_json::json!({"model_catalog":{"aliases":aliases,"models":[]}});
        let expected = aliases.as_array().unwrap().len();
        let prepared = PluginPreparation::prepare(&runtime, snapshot)
            .await
            .unwrap();
        assert_eq!(prepared.model_aliases().len(), expected);
        drop(prepared);
        runtime.shutdown().await;
        super::wait_until_empty(cache.path()).await;
    }

    let (cache, store, runtime) =
        super::setup_with_contributions(Contributions::from([crate::support::contribution(
            Capability::ModelCatalog,
            vec![Stage::Registration],
            vec![],
            vec![],
        )]))
        .await;
    let mut snapshot = store.snapshot.lock().unwrap().clone();
    snapshot.instances[0].configuration = serde_json::json!({
        "model_catalog":{"aliases":[{"id":"alias","provider":"openai","model":"target"}],"models":[]}
    });
    let mut other = snapshot.instances[0].clone();
    other.id = "instance-two".into();
    snapshot.instances.push(other);
    let prepared = PluginPreparation::prepare(&runtime, snapshot)
        .await
        .unwrap();
    assert_eq!(prepared.model_aliases().len(), 2);
    assert_eq!(prepared.model_aliases()[0].owner, "instance-one");
    assert_eq!(prepared.model_aliases()[1].owner, "instance-two");
    drop(prepared);
    runtime.shutdown().await;
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn failed_candidate_leaves_the_previous_generation_ready() {
    let (cache, store, runtime) = super::setup().await;
    let snapshot = store.snapshot.lock().unwrap().clone();
    let active = PluginPreparation::prepare(&runtime, snapshot.clone())
        .await
        .unwrap();
    let mut candidate = snapshot;
    candidate.instances[0].configuration = serde_json::json!({"startup":"fail"});
    assert!(
        PluginPreparation::prepare(&runtime, candidate)
            .await
            .is_err()
    );
    assert!(active.is_ready());
    drop(active);
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn disabled_missing_artifacts_do_not_block_the_remaining_generation_or_offline_recovery() {
    let (cache, store, runtime) = super::setup().await;
    let mut snapshot = store.snapshot.lock().unwrap().clone();
    let mut missing = snapshot.instances[0].clone();
    missing.id = "missing".into();
    missing.enabled = false;
    missing.artifact_sha256 = "0".repeat(64);
    snapshot.instances.push(missing);
    let active = PluginPreparation::prepare(&runtime, snapshot)
        .await
        .unwrap();
    assert!(active.is_ready());
    drop(active);
    super::wait_until_empty(cache.path()).await;
    let restored = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    assert!(restored.is_ready());
    drop(restored);
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn preparation_cannot_mix_a_newer_persisted_revision_with_an_older_snapshot() {
    let (_cache, _store, runtime) = super::setup().await;
    assert!(
        ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(2).unwrap())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn restoring_a_failed_plugin_keeps_other_instances_ready_and_reports_only_its_failure() {
    let (cache, store, runtime) = super::setup().await;
    let snapshot = {
        let mut snapshot = store.snapshot.lock().unwrap();
        let mut failed = snapshot.instances[0].clone();
        failed.id = "failed-plugin".into();
        failed.configuration = serde_json::json!({"startup":"fail"});
        snapshot.instances.insert(0, failed);
        snapshot.clone()
    };
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .expect("one failed plugin must not stop restoration");
    assert!(generation.can_serve());
    let diagnostics = gateway_admin::ports::plugins::PluginRuntimeDiagnostics::runtime_diagnostics(
        &runtime,
        &snapshot,
        Some(1),
        Some(&generation),
    )
    .await
    .unwrap();
    assert_eq!(
        diagnostics["failed-plugin"].status,
        PluginInstanceRuntimeStatus::PreparationFailed
    );
    assert!(diagnostics["failed-plugin"].failure.is_some());
    assert_eq!(
        diagnostics["instance-one"].status,
        PluginInstanceRuntimeStatus::Running
    );
    let reused = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    assert_eq!(
        generation.id(),
        reused.id(),
        "quarantined failures do not restart on every request"
    );
    drop(reused);
    drop(generation);
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn an_existing_failed_plugin_does_not_prevent_editing_an_unrelated_instance() {
    let (cache, store, runtime) = super::setup().await;
    let mut snapshot = store.snapshot.lock().unwrap().clone();
    let mut failed = snapshot.instances[0].clone();
    failed.id = "failed-plugin".into();
    failed.configuration = serde_json::json!({"startup":"fail"});
    snapshot.instances.push(failed);
    snapshot.config_revision = Revision::new(2).unwrap();
    snapshot.instances[0].revision = snapshot.config_revision;
    let candidate = PluginPreparation::prepare(&runtime, snapshot)
        .await
        .expect("only the instance being changed must successfully prepare");
    assert!(candidate.can_serve());
    drop(candidate);
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn endpoint_publication_tracks_the_active_directory_and_keeps_the_old_lease() {
    let mut config = super::provider_config("https://example.invalid");
    let registration = &mut config["provider_registration"];
    registration["endpoints"] = json!([
        {"method":"POST","path":"/work","operation":"vendor.index","model":"$model"},
        {"method":"PATCH","path":"/work/{id}","operation":"vendor.update"},
        {"method":"GET","path":"/socket","operation":"vendor.relay","websocket":true}
    ]);
    registration["models"][0]["operations"] = json!(["vendor.index"]);
    let (_cache, store, runtime, _ports) = super::setup_provider(config).await;
    let mut snapshot = store.snapshot.lock().unwrap().clone();
    let active = PluginPreparation::prepare(&runtime, snapshot.clone())
        .await
        .unwrap();
    let first = active.endpoints().unwrap();
    assert!(first.requires_model("POST", "/work", false));
    assert!(first.contains("PATCH", "/work/1", false));
    assert!(!first.contains("GET", "/socket", false));
    assert!(first.contains("GET", "/socket", true));

    // 只改目录，进程配置原样复用，纯服务入口不依赖目录
    store.snapshot.lock().unwrap().instances[0].configuration["provider_catalog"] =
        json!({"revision":1, "models":[]});
    snapshot.config_revision = Revision::new(2).unwrap();
    let withdrawn = PluginPreparation::prepare(&runtime, snapshot.clone())
        .await
        .unwrap();
    let second = withdrawn.endpoints().unwrap();
    assert!(!second.contains("POST", "/work", false));
    assert!(second.contains("PATCH", "/work/2", false));
    snapshot.instances[0].enabled = false;
    snapshot.config_revision = Revision::new(3).unwrap();
    let disabled = PluginPreparation::prepare(&runtime, snapshot)
        .await
        .unwrap();
    assert!(disabled.endpoints().is_none());
    assert!(first.contains("POST", "/work", false));
    assert!(second.contains("GET", "/socket", true));
}

#[tokio::test]
async fn invalid_endpoint_templates_and_prices_do_not_replace_a_live_service() {
    let config = json!({
        "provider_id":"p-team-a",
        "provider_registration":{
            "provider_id":"p-team-a","display_name":"Team A","protocol":"service",
            "endpoints":[{"method":"POST","path":"/jobs","operation":"lab.run"}]
        },
        "management_registration":{"routes":[{"method":"GET","path":"facts","request_content_types":[],"response_content_types":["application/json"]}]}
    });
    let (_cache, store, runtime, _ports) = super::setup_provider_pool(config, 0).await;
    let snapshot = store.snapshot.lock().unwrap().clone();
    let active = PluginPreparation::prepare(&runtime, snapshot.clone())
        .await
        .unwrap();
    assert!(active.models().is_empty());
    for bad in [
        json!({"method":"POST","path":"/jobs","operation":"duplicate"}),
        json!({"method":"GET","path":"/jobs/{id}","operation":" "}),
        json!({"method":"GET","path":"jobs/{id}","operation":"lookup"}),
        json!({"method":"GET","path":"/jobs/{id}","operation":"lookup",
               "price":{"kind":"tokens","input_per_million":"bad","output_per_million":"0"}}),
        json!({"method":"GET","path":"/jobs/{id}","operation":"lookup",
               "account":{"bound":{"parameter":"missing"}}}),
    ] {
        let mut candidate = snapshot.clone();
        candidate.config_revision = Revision::new(2).unwrap();
        candidate.instances[0].revision = candidate.config_revision;
        let registration = &mut candidate.instances[0].configuration["provider_registration"];
        registration["authentication_kinds"] = json!(["example"]);
        registration["endpoints"]
            .as_array_mut()
            .unwrap()
            .push(bad.clone());
        let Err(error) = PluginPreparation::prepare(&runtime, candidate).await else {
            panic!("invalid endpoint was published: {bad}");
        };
        assert_eq!(error.kind(), gateway_admin::model::AdminErrorKind::Invalid);
        assert!(active.is_ready());
        assert!(active.endpoints().unwrap().contains("POST", "/jobs", false));
    }
}
