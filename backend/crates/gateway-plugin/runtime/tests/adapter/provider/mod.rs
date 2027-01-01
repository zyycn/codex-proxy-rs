//! 独立平台的冻结执行器、受管与自主调用、计价及冷流生命周期

pub(crate) mod endpoints;
mod registration;

use std::{
    num::NonZeroU32,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant, SystemTime},
};

use futures::StreamExt as _;
use gateway_admin::model::{AdminError, AdminErrorKind};
use gateway_core::{
    account::{AccountSelectionPolicy, ProviderAccountId, RotationStrategy},
    engine::{
        AccountAttemptContext, AttemptContext, ModelRequestId, RequestAttemptContext,
        provider::{ProviderRequest, ProviderStream},
    },
    error::{ProviderError, ProviderErrorKind},
    event::GatewayEvent,
    lifecycle::CancellationToken,
    metering::PricingOverrides,
    operation::{
        GenerateRequest, ImageRequest, ImageRequestKind, Operation, ProtocolPayload,
        RawJsonPayload, StandaloneSearchRequest, TokenCountRequest,
    },
    policy::ClientApiKeyId,
    routing::{
        AccountGroupId, ClientRoutingScope, ConfigRevision, FrozenAccountScope, ProviderKind,
        PublicModelId, RoutingGroupSnapshot, RuntimeAccount, RuntimeAccountDirectory,
        RuntimeSnapshot,
        extensions::{ExtensionPreparationPort, ExtensionSetReference},
    },
    settings::SettingsValues,
    upstream::UpstreamSendState,
};
use gateway_plugin_runtime::PluginRuntime;
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

use crate::{
    generation::{provider_config, setup_provider, setup_provider_pool, single_proxy_resolution},
    support::provider::{ACCOUNT_ID, GROUP_ID},
};

pub(crate) async fn execute(runtime: &PluginRuntime) -> Result<ProviderStream, ProviderError> {
    execute_with_pricing(runtime, PricingOverrides::new()).await
}

async fn execute_with_pricing(
    runtime: &PluginRuntime,
    pricing: PricingOverrides,
) -> Result<ProviderStream, ProviderError> {
    let revision = ConfigRevision::new(1).unwrap();
    let generation = ExtensionPreparationPort::prepare(runtime, revision)
        .await
        .unwrap();
    execute_model(runtime, generation, "p-team-a", pricing, None).await
}

pub(crate) async fn execute_in_generation(
    runtime: &PluginRuntime,
    generation: ExtensionSetReference,
    provider_id: &str,
) -> Result<ProviderStream, ProviderError> {
    execute_model(
        runtime,
        generation,
        provider_id,
        PricingOverrides::new(),
        None,
    )
    .await
}

fn request_snapshot(
    generation: &ExtensionSetReference,
    kind: ProviderKind,
    accounts: impl Iterator<Item = ProviderAccountId>,
) -> (RuntimeSnapshot, Arc<FrozenAccountScope>) {
    let group = AccountGroupId::new(GROUP_ID).unwrap();
    let directory = Arc::new(RuntimeAccountDirectory::new(
        accounts
            .map(|id| {
                (
                    id,
                    RuntimeAccount::new(kind.clone(), [group.clone()].into()),
                )
            })
            .collect(),
    ));
    let scope = Arc::new(FrozenAccountScope::new(
        Arc::clone(&directory),
        ClientRoutingScope::restricted(
            vec![RoutingGroupSnapshot::new(group.clone(), "Team".into())],
            [group].into(),
            [kind].into(),
        )
        .unwrap(),
    ));
    let snapshot = RuntimeSnapshot::new(
        ConfigRevision::new(1).unwrap(),
        SettingsValues::new(1, "smart", Default::default(), None, None),
        vec![],
        vec![],
        vec![],
    )
    .unwrap()
    .with_account_directory(directory)
    .with_extensions(Some(generation.clone()));
    (snapshot, scope)
}

async fn execute_model(
    runtime: &PluginRuntime,
    generation: ExtensionSetReference,
    provider_id: &str,
    pricing: PricingOverrides,
    operation: Option<Operation>,
) -> Result<ProviderStream, ProviderError> {
    let kind = ProviderKind::new(provider_id).unwrap();
    let id = PublicModelId::new(format!("{provider_id}/chat")).unwrap();
    let model = generation
        .models()
        .iter()
        .find(|model| model.provider == kind && model.id == id)
        .expect("published platform model");
    let (snapshot, scope) = request_snapshot(&generation, kind, model.accounts.iter().cloned());
    let operation = operation.unwrap_or_else(|| {
        Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object(
                model.protocol.clone(),
                [
                    ("model".into(), json!(id.as_str())),
                    ("input".into(), json!("test")),
                ]
                .into_iter()
                .collect(),
            )
            .unwrap(),
        ))
    });
    let plan = snapshot
        .plan(&id, &operation, scope, &Default::default())
        .unwrap();
    let [candidate] = plan.candidates() else {
        panic!("expected one platform")
    };
    execute_request(
        runtime,
        generation,
        "key-one",
        ProviderRequest::new(operation, candidate.clone()),
        pricing,
    )
    .await
}

async fn execute_request(
    runtime: &PluginRuntime,
    generation: ExtensionSetReference,
    key_id: &str,
    request: ProviderRequest,
    pricing: PricingOverrides,
) -> Result<ProviderStream, ProviderError> {
    let candidate = request.candidate();
    let provider = runtime
        .execution_registry()
        .provider(&generation, candidate.provider())
        .unwrap();
    let one = NonZeroU32::new(1).unwrap();
    let context = AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new("req_one").unwrap(),
            ClientApiKeyId::new(key_id).unwrap(),
        )
        .with_request_body_limit(1024 * 1024)
        .with_pricing(Arc::new(pricing)),
        one,
        SystemTime::now() + Duration::from_secs(5),
        AccountSelectionPolicy::new(RotationStrategy::RoundRobin, one),
        AccountAttemptContext::new(Default::default(), None, None)
            .with_account_scope(Arc::clone(candidate.account_scope())),
        None,
        CancellationToken::new(),
    );
    let stream = provider.execute(request, context).await?;
    // 独立驱动 Provider 的夹具与实际请求一样持有发布代次
    Ok(ProviderStream::new(
        stream.metadata().clone(),
        stream,
        generation,
    ))
}

fn config(base_url: &str) -> Value {
    let mut config = provider_config(base_url);
    config["upstream_callbacks"] = json!([{
        "method":"host.upstream.http.do",
        "params":{"method":"POST","path":"/generate","headers":[]},"body":"request"
    }]);
    config["upstream_events"] = json!([
        {"event":{"facts":[{"type":"started","id":"provider-result","model":"chat-v2"}]}},
        {"event":{"facts":[{"type":"usage","usage":{"input_tokens":7,"output_tokens":2}},
        {"type":"completed","id":"provider-result","model":"chat-v2","reason":"stop"}]},"wire":"http"}
    ]);
    config
}

#[tokio::test]
async fn model_capabilities_share_the_instance_pool_and_respect_explicit_accounts() {
    let mut config = provider_config("https://example.invalid");
    let models = config["provider_registration"]["models"]
        .as_array_mut()
        .unwrap();
    for (id, accounts) in [("shared", json!([])), ("limited", json!([ACCOUNT_ID]))] {
        let mut model = models[0].clone();
        model["id"] = json!(id);
        model["upstream_model"] = json!(id);
        model["account_ids"] = accounts;
        models.push(model);
    }
    let (_cache, _store, runtime, _ports) = setup_provider_pool(config, 2).await;
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let provider = runtime
        .execution_registry()
        .provider(&generation, &ProviderKind::new("p-team-a").unwrap())
        .unwrap();
    let catalog = provider.query_model_capabilities().await.unwrap();
    let accounts = |name: &str| {
        catalog
            .iter()
            .find(|model| model.upstream_model().as_str() == name)
            .unwrap()
            .catalog_accounts()
            .unwrap()
    };
    let pool = accounts("chat-v2");
    assert_eq!(pool.len(), 2);
    assert!(std::ptr::eq(pool, accounts("shared")));
    assert!(
        accounts("limited")
            .iter()
            .map(ProviderAccountId::as_str)
            .eq([ACCOUNT_ID])
    );
}

#[tokio::test]
async fn unpolled_stream_releases_the_only_lease_without_a_business_call() {
    let server = MockServer::start().await;
    let marker = tempfile::tempdir().unwrap();
    let file = marker.path().join("execute");
    let mut config = config(&server.uri());
    config["upstream_marker"] = json!(file);
    let (_cache, _store, runtime, ports) = setup_provider(config).await;
    let stream = execute(&runtime).await.unwrap();
    assert_eq!(ports.active_leases(), 1);
    assert_eq!(ports.credential_reads.load(Ordering::SeqCst), 1);
    assert_eq!(ports.checks.lock().unwrap().len(), 1);
    assert_eq!(stream.metadata().provider().as_str(), "p-team-a");
    assert_eq!(
        stream.metadata().upstream_model().unwrap().as_str(),
        "chat-v2"
    );
    assert_eq!(stream.metadata().account_id().unwrap().as_str(), ACCOUNT_ID);
    drop(stream);
    assert_eq!(ports.active_leases(), 0);
    runtime.shutdown().await;
    assert!(!file.exists());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn selected_account_is_rechecked_and_charged_using_the_frozen_actual_model() {
    for (price, settings, expected) in [
        (true, json!({}), Some(110_000)),
        (false, json!({}), None),
        (
            false,
            json!({"p-team-a":{"chat-v2":{"multiplierBps":15000,"bands":{
                "standard":{"input":"2","output":"3","cacheRead":"1","cacheWrite":"2"}
            }}}}),
            Some(300_000),
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/generate"))
            .and(header("authorization", "Bearer provider-test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = config(&server.uri());
        config["provider_sign_request"] = json!(true);
        if !price {
            config["provider_registration"]["models"][0]["price"] = Value::Null;
        }
        let (_cache, _store, runtime, ports) = setup_provider(config).await;
        let mut stream = execute_with_pricing(&runtime, serde_json::from_value(settings).unwrap())
            .await
            .unwrap();
        let mut costs = Vec::new();
        while let Some(event) = stream.next().await {
            for fact in event.unwrap().canonical_facts() {
                if let GatewayEvent::CalculatedCost(cost) = fact {
                    costs.push(cost.total().amount().scaled());
                }
            }
        }
        assert_eq!(costs, expected.into_iter().collect::<Vec<_>>());
        assert_eq!(ports.active_leases(), 0);
        {
            let checks = ports.checks.lock().unwrap();
            assert_eq!(checks.len(), 2);
            for check in &*checks {
                assert_eq!(check.model_id.as_deref(), Some("chat-v2"));
                assert_eq!(check.group_ids, [GROUP_ID]);
                assert_eq!(check.client_key_id, "key-one");
                assert_eq!(check.catalog_revision, 0);
            }
        }
        server.verify().await;
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn ineligible_or_revoked_account_never_exposes_credentials_or_leaks_capacity() {
    for case in [
        "disabled",
        "expired",
        "unavailable",
        "foreign_group",
        "revoked",
        "authorization_unavailable",
    ] {
        let server = MockServer::start().await;
        let (_cache, _store, runtime, ports) = setup_provider(config(&server.uri())).await;
        {
            let account = &mut ports.accounts.lock().unwrap()[0];
            match case {
                "disabled" => account.enabled = false,
                "expired" => account.expires_at_ms = Some(1),
                "unavailable" => account.unavailable_until_ms = Some(i64::MAX),
                "foreign_group" => account.group_ids.clear(),
                "revoked" => {
                    *ports.authorization_failure.lock().unwrap() = Some(AdminErrorKind::Conflict)
                }
                "authorization_unavailable" => {
                    *ports.authorization_failure.lock().unwrap() = Some(AdminErrorKind::Unavailable)
                }
                _ => unreachable!(),
            }
        }
        let Err(error) = execute(&runtime).await else {
            panic!("unexpected admission for {case}")
        };
        let expected = match case {
            "revoked" => ProviderErrorKind::PermissionDenied,
            "authorization_unavailable" => ProviderErrorKind::ProviderInfrastructureUnavailable,
            _ => ProviderErrorKind::NoEligibleAccount,
        };
        assert_eq!(error.kind(), expected, "{case}");
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert!(error.retry_is_prohibited());
        assert_eq!(
            ports.checks.lock().unwrap().len(),
            usize::from(matches!(case, "revoked" | "authorization_unavailable"))
        );
        assert_eq!(ports.credential_reads.load(Ordering::SeqCst), 0);
        assert_eq!(ports.active_leases(), 0);
        assert!(server.received_requests().await.unwrap().is_empty());
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn a_disabled_proxy_excludes_only_its_accounts_and_never_uses_the_default_exit() {
    for (error, size, expected) in [
        (AdminErrorKind::Invalid, 3, None),
        (AdminErrorKind::NotFound, 3, None),
        (
            AdminErrorKind::Invalid,
            1,
            Some(ProviderErrorKind::NoEligibleAccount),
        ),
        (
            AdminErrorKind::Unavailable,
            3,
            Some(ProviderErrorKind::ProviderInfrastructureUnavailable),
        ),
    ] {
        let (_cache, _store, runtime, ports) =
            setup_provider_pool(config("https://unused.invalid"), size).await;
        let proxies = single_proxy_resolution(Err(AdminError::new(error, "proxy unavailable")));
        runtime.bind_proxy_ports(&proxies).unwrap();
        for account in ports.accounts.lock().unwrap().iter_mut().take(2) {
            account.proxy_id = Some("proxy_login".into());
        }
        match execute(&runtime).await {
            Ok(stream) => {
                assert_eq!(expected, None);
                assert_eq!(stream.metadata().account_id().unwrap().as_str(), "acct_003");
                assert_eq!(ports.lease_batches.lock().unwrap().as_slice(), [1]);
                assert_eq!(ports.checks.lock().unwrap()[0].account_id, "acct_003");
            }
            Err(error) => {
                assert_eq!(Some(error.kind()), expected);
                assert_eq!(error.send_state(), UpstreamSendState::NotSent);
                assert!(error.retry_is_prohibited());
                assert!(ports.checks.lock().unwrap().is_empty());
            }
        }
        assert_eq!(
            ports.credential_reads.load(Ordering::SeqCst),
            usize::from(expected.is_none())
        );
        assert_eq!(ports.active_leases(), 0);
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn only_a_managed_rejection_allows_replay() {
    for status in [200, 429] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/generate"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = config(&server.uri());
        config["upstream_events"] = json!([{
            "event":{"facts":[]},
            "failure":{"kind":"rate_limited","status":429,"retry_after_ms":1500,"message":"busy"}
        }]);
        let (_cache, _store, runtime, ports) = setup_provider(config).await;
        let mut stream = execute(&runtime).await.unwrap();
        let error = stream.next().await.unwrap().unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
        assert_eq!(error.send_state(), UpstreamSendState::Sent);
        assert_eq!(error.replay_is_safe(), status == 429);
        assert_eq!(error.retry_is_prohibited(), status != 429);
        drop(stream);
        assert_eq!(ports.active_leases(), 0);
        server.verify().await;
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn account_pool_size_does_not_multiply_plugin_calls_or_credential_reads() {
    for size in [1, 100] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/generate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let records = tempfile::tempdir().unwrap();
        let marker = records.path().join("calls");
        let mut config = config(&server.uri());
        config["upstream_marker"] = json!(marker);
        let (_cache, _store, runtime, ports) = setup_provider_pool(config, size).await;
        let start = Instant::now();
        let mut stream = execute(&runtime).await.unwrap();
        let prepared = start.elapsed();
        let selected = stream.metadata().account_id().unwrap().as_str().to_owned();
        assert_eq!(ports.accounts.lock().unwrap().len(), size);
        assert_eq!(ports.lease_batches.lock().unwrap().as_slice(), [size]);
        assert_eq!(ports.account_reads.load(Ordering::SeqCst), 1);
        assert_eq!(ports.credential_reads.load(Ordering::SeqCst), 1);
        assert!(!marker.exists());
        stream.next().await.unwrap().unwrap();
        let initial = start.elapsed();
        while let Some(next) = stream.next().await {
            next.unwrap();
        }
        eprintln!(
            "provider accounts={size} prepared={prepared:?} first_event={initial:?} end={:?}",
            start.elapsed()
        );
        let calls = std::fs::read_to_string(marker).unwrap();
        assert_eq!(calls.lines().count(), 1);
        let call: Value = serde_json::from_str(calls.trim()).unwrap();
        assert_eq!(call["account"], selected);
        assert_eq!(call["model"], "chat-v2");
        assert_eq!(call["credential_matches"], true);
        // 账号声明 bearer 也不代表宿主可替插件追加鉴权头
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].headers.contains_key("authorization"));
        assert_eq!(ports.active_leases(), 0);
        server.verify().await;
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn invalid_terminals_discard_delivery_but_retain_known_metering() {
    for case in ["continuation", "duplicate", "rpc_error"] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/generate"))
            .and(header("x-api-key", "provider-test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = config(&server.uri());
        config["provider_registration"]["authentication_kinds"] = json!(["x-api-key"]);
        config["provider_sign_request"] = json!(true);
        match case {
            "continuation" => {
                config["upstream_events"][1]["continuation"] = json!({
                    "scope":"persisted","upstream_response_id":"response","state":{}
                })
            }
            "duplicate" => {
                let events = config["upstream_events"].as_array_mut().unwrap();
                events.push(events[1].clone());
            }
            "rpc_error" => config["upstream_tail_error"] = json!(true),
            _ => unreachable!(),
        }
        let (_cache, _store, runtime, ports) = setup_provider(config).await;
        ports.accounts.lock().unwrap()[0].authentication_kind = "x-api-key".into();
        let mut stream = execute(&runtime).await.unwrap();
        stream.next().await.unwrap().unwrap();
        let mut error = stream.next().await.unwrap().unwrap_err();
        assert!(error.retry_is_prohibited());
        assert_eq!(error.send_state(), UpstreamSendState::Sent);
        let events = error.take_atomic_client_events();
        let facts = events
            .iter()
            .flat_map(|event| event.canonical_facts())
            .collect::<Vec<_>>();
        assert!(matches!(
            facts.as_slice(),
            [GatewayEvent::Usage(_), GatewayEvent::CalculatedCost(_)]
        ));
        assert!(events.iter().all(|event| event.wire_event().is_none()));
        drop(stream);
        assert_eq!(ports.active_leases(), 0);
        server.verify().await;
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn declaring_a_managed_upstream_still_allows_a_local_response() {
    let server = MockServer::start().await;
    let mut config = config(&server.uri());
    config["upstream_callbacks"] = json!([]);
    config["upstream_events"][1]["wire"] = Value::Null;
    let (_cache, _store, runtime, ports) = setup_provider(config).await;
    let mut stream = execute(&runtime).await.unwrap();
    let mut completed = 0;
    while let Some(event) = stream.next().await {
        for fact in event.unwrap().canonical_facts() {
            if matches!(fact, GatewayEvent::Completed(_)) {
                completed += 1;
            }
        }
    }
    assert_eq!(completed, 1);
    assert_eq!(ports.active_leases(), 0);
    assert!(server.received_requests().await.unwrap().is_empty());
    runtime.shutdown().await;
}

fn local_config() -> Value {
    let mut config = provider_config("https://unused.invalid");
    let registration = &mut config["provider_registration"];
    registration["upstream"] = Value::Null;
    registration["authentication_kinds"] = json!(["custom-session"]);
    registration["protocol"] = json!("custom-text");
    registration["models"][0]["price"] = json!({
        "kind":"plugin","configuration":{"per_request":"0.125"}
    });
    config["upstream_callbacks"] = json!([]);
    config["upstream_events"] = json!([
        {"event":{"facts":[{"type":"started","id":"local-result","model":"chat-v2"}]}},
        {"event":{"facts":[{"type":"completed","id":"local-result","model":"chat-v2","reason":"stop"}]},
         "cost_usd":"0.125"}
    ]);
    config
}

#[tokio::test]
async fn plugin_receives_selected_credentials_and_prices_local_execution_without_usage() {
    let records = tempfile::tempdir().unwrap();
    let marker = records.path().join("call");
    let mut config = local_config();
    let data = json!({"pages":8,"source":"offline"});
    config["upstream_events"][1]["provider_data"] = data.clone();
    let price = config["provider_registration"]["models"][0]["price"].clone();
    config["upstream_marker"] = json!(marker);
    let (_cache, _store, runtime, ports) = setup_provider(config).await;
    ports.accounts.lock().unwrap()[0].authentication_kind = "custom-session".into();
    let mut stream = execute(&runtime).await.unwrap();
    assert_eq!(stream.metadata().transport().as_str(), "plugin");
    assert!(!marker.exists());
    let mut facts = Vec::new();
    while let Some(event) = stream.next().await {
        let event = event.unwrap();
        if matches!(
            event.canonical_facts().last(),
            Some(GatewayEvent::Completed(_))
        ) {
            let observation = event.response_observation().unwrap();
            assert_eq!(observation.transport().as_str(), "plugin");
            assert_eq!(
                observation.provider_metadata().unwrap().as_json(),
                data.to_string()
            );
        }
        facts.extend_from_slice(event.canonical_facts());
    }
    let [
        GatewayEvent::Started(_),
        GatewayEvent::CalculatedCost(cost),
        GatewayEvent::Completed(_),
    ] = facts.as_slice()
    else {
        panic!("expected a single calculated amount before completion without usage")
    };
    assert_eq!(cost.total().amount().scaled(), 1_250_000_000);
    let call: Value = serde_json::from_slice(&std::fs::read(marker).unwrap()).unwrap();
    assert_eq!(call["account"], ACCOUNT_ID);
    assert_eq!(call["model"], "chat-v2");
    assert_eq!(call["operation"], "generate");
    assert_eq!(call["protocol"], "custom-text");
    assert_eq!(call["authentication_kind"], "custom-session");
    assert_eq!(call["credential_matches"], true);
    assert_eq!(call["price"], price);
    assert_eq!(ports.credential_reads.load(Ordering::SeqCst), 1);
    assert_eq!(ports.active_leases(), 0);
    runtime.shutdown().await;
}

#[tokio::test]
async fn failed_authorization_before_first_poll_blocks_credential_delivery_to_the_worker() {
    for (failure, expected) in [
        (
            AdminErrorKind::Conflict,
            ProviderErrorKind::PermissionDenied,
        ),
        (
            AdminErrorKind::Unavailable,
            ProviderErrorKind::ProviderInfrastructureUnavailable,
        ),
    ] {
        let records = tempfile::tempdir().unwrap();
        let marker = records.path().join("call");
        let mut config = local_config();
        config["upstream_marker"] = json!(marker);
        let (_cache, _store, runtime, ports) = setup_provider(config).await;
        ports.accounts.lock().unwrap()[0].authentication_kind = "custom-session".into();
        let mut stream = execute(&runtime).await.unwrap();
        assert_eq!(ports.active_leases(), 1);
        assert_eq!(ports.credential_reads.load(Ordering::SeqCst), 1);
        *ports.authorization_failure.lock().unwrap() = Some(failure);
        let error = stream.next().await.unwrap().unwrap_err();
        assert_eq!(error.kind(), expected);
        assert!(error.retry_is_prohibited());
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert_eq!(ports.checks.lock().unwrap().len(), 2);
        assert_eq!(ports.active_leases(), 0);
        runtime.shutdown().await;
        assert!(!marker.exists());
    }
}

#[tokio::test]
async fn plugin_amount_uses_the_effective_multiplier_even_without_a_catalog_price() {
    for declared in [true, false] {
        let mut config = local_config();
        if !declared {
            config["provider_registration"]["models"][0]["price"] = Value::Null;
        }
        let (_cache, _store, runtime, ports) = setup_provider(config).await;
        ports.accounts.lock().unwrap()[0].authentication_kind = "custom-session".into();
        let pricing = serde_json::from_value(json!({
            "p-team-a":{"chat-v2":{"multiplierBps":15000,"bands":{}}}
        }))
        .unwrap();
        let mut stream = execute_with_pricing(&runtime, pricing).await.unwrap();
        let mut amounts = Vec::new();
        while let Some(event) = stream.next().await {
            for fact in event.unwrap().canonical_facts() {
                if let GatewayEvent::CalculatedCost(cost) = fact {
                    amounts.push(cost.total().amount().scaled());
                }
            }
        }
        assert_eq!(amounts, [1_875_000_000]);
        assert_eq!(ports.active_leases(), 0);
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn custom_protocol_forwards_image_search_and_native_token_count_operations() {
    let records = tempfile::tempdir().unwrap();
    let marker = records.path().join("calls");
    let mut config = local_config();
    let model = &mut config["provider_registration"]["models"][0];
    model["operations"] = json!(["generate_image", "search", "count_tokens"]);
    model["features"] = json!([]);
    config["upstream_marker"] = json!(marker);
    let (_cache, _store, runtime, ports) = setup_provider(config).await;
    ports.accounts.lock().unwrap()[0].authentication_kind = "custom-session".into();
    let generation = ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let payload = RawJsonPayload::new(
        "custom-text",
        r#"{"model":"p-team-a/chat","input":"test"}"#.into(),
    )
    .unwrap();
    for operation in [
        Operation::GenerateImage(ImageRequest::from_raw_json(
            ImageRequestKind::Generation,
            payload.clone(),
        )),
        Operation::Search(StandaloneSearchRequest::from_raw_json(payload.clone())),
        Operation::CountTokens(
            TokenCountRequest::from_raw_json(payload).requiring_native_protocol(),
        ),
    ] {
        let mut stream = execute_model(
            &runtime,
            generation.clone(),
            "p-team-a",
            PricingOverrides::new(),
            Some(operation),
        )
        .await
        .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        assert_eq!(ports.active_leases(), 0);
    }
    let calls = std::fs::read_to_string(marker).unwrap();
    let operations = calls
        .lines()
        .map(|line| {
            let call: Value = serde_json::from_str(line).unwrap();
            assert_eq!(call["protocol"], "custom-text");
            call["operation"].clone()
        })
        .collect::<Vec<_>>();
    assert_eq!(operations, ["generate_image", "search", "count_tokens"]);
    runtime.shutdown().await;
}

#[tokio::test]
async fn missing_plugin_cost_rejects_completion_without_leaking_the_lease() {
    let mut config = local_config();
    config["upstream_events"][1]
        .as_object_mut()
        .unwrap()
        .remove("cost_usd");
    let (_cache, _store, runtime, ports) = setup_provider(config).await;
    ports.accounts.lock().unwrap()[0].authentication_kind = "custom-session".into();
    let mut stream = execute(&runtime).await.unwrap();
    stream.next().await.unwrap().unwrap();
    let error = stream.next().await.unwrap().unwrap_err();
    assert_eq!(error.kind(), ProviderErrorKind::Protocol);
    assert!(error.retry_is_prohibited());
    drop(stream);
    assert_eq!(ports.active_leases(), 0);
    runtime.shutdown().await;
}
