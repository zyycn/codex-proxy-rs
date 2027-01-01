//! 独立端点从已发布注册表到真实插件进程的流、计费及任务归属

mod bindings;

use std::sync::{Arc, atomic::Ordering};

use bytes::Bytes;
use futures::{StreamExt as _, stream};
use gateway_admin::model::AdminErrorKind;
use gateway_core::{
    account::ProviderAccountId,
    engine::provider::{ProviderRequest, ProviderStream},
    error::{ProviderError, ProviderErrorKind},
    event::GatewayEvent,
    metering::PricingOverrides,
    operation::{Operation, ProviderHttpHeader, ProviderHttpRequest, RawHttpPayload},
    routing::{
        ConfigRevision, ProviderKind,
        extensions::{ExtensionPreparationPort, ExtensionSetReference},
    },
    upstream::UpstreamSendState,
};
use gateway_plugin_runtime::PluginRuntime;
use serde_json::{Value, json};

use crate::{
    generation::{provider_config, setup_provider_pool},
    support::provider::{
        BindingCall::{Bind, Lookup},
        ProviderPorts,
    },
};

struct Call<'a> {
    method: &'a str,
    path: &'a str,
    websocket: bool,
    model: Option<&'a str>,
    key: &'a str,
    query: Option<String>,
    headers: Vec<ProviderHttpHeader>,
}

impl<'a> Call<'a> {
    fn new(method: &'a str, path: &'a str) -> Self {
        Self {
            method,
            path,
            websocket: false,
            model: None,
            key: "key-one",
            query: None,
            headers: vec![],
        }
    }

    async fn start(
        self,
        runtime: &PluginRuntime,
        generation: ExtensionSetReference,
        accounts: impl Iterator<Item = ProviderAccountId>,
        payload: RawHttpPayload,
    ) -> Result<ProviderStream, ProviderError> {
        let kind = ProviderKind::new("p-team-a").unwrap();
        let (snapshot, scope) = super::request_snapshot(&generation, kind.clone(), accounts);
        let matched = snapshot
            .resolve_endpoint(self.method, self.path, self.websocket, self.model)
            .unwrap();
        let model = matched.upstream_model.clone();
        let operation = Operation::ProviderHttp(
            ProviderHttpRequest::for_endpoint(matched, self.query, self.headers, payload).unwrap(),
        );
        let plan = snapshot
            .plan_provider_endpoint(
                &kind,
                model.as_ref(),
                &operation,
                scope,
                &Default::default(),
            )
            .unwrap();
        let [candidate] = plan.candidates() else {
            panic!("expected one registered endpoint")
        };
        super::execute_request(
            runtime,
            generation,
            self.key,
            ProviderRequest::new(operation, candidate.clone()),
            PricingOverrides::new(),
        )
        .await
    }
}

/// 上传回调的独立测试同样经过解析、路由和真实插件调用
pub(crate) async fn execute(
    runtime: &PluginRuntime,
    method: &str,
    path: &str,
    websocket: bool,
    payload: RawHttpPayload,
) -> Result<ProviderStream, ProviderError> {
    let generation = ExtensionPreparationPort::prepare(runtime, ConfigRevision::new(1).unwrap())
        .await
        .unwrap();
    let mut call = Call::new(method, path);
    call.websocket = websocket;
    call.start(runtime, generation, std::iter::empty(), payload)
        .await
}

pub(crate) fn config(endpoints: Value, results: Value) -> Value {
    let mut config = provider_config("https://unused.invalid");
    let registration = &mut config["provider_registration"];
    registration["upstream"] = Value::Null;
    registration["models"] = json!([]);
    registration["endpoints"] = endpoints;
    config["endpoint_results"] = results;
    config
}

struct Fixture {
    runtime: PluginRuntime,
    generation: ExtensionSetReference,
    ports: Arc<ProviderPorts>,
    accounts: Vec<ProviderAccountId>,
    marker: std::path::PathBuf,
    _cache: tempfile::TempDir,
    _markers: tempfile::TempDir,
}

impl Fixture {
    async fn new(mut config: Value, size: usize) -> Self {
        let markers = tempfile::tempdir().unwrap();
        let marker = markers.path().join("calls");
        config["endpoint_marker"] = json!(marker);
        if size == 0 {
            config["provider_registration"]["authentication_kinds"] = json!([]);
        }
        let (cache, _store, runtime, ports) = setup_provider_pool(config, size).await;
        let generation =
            ExtensionPreparationPort::prepare(&runtime, ConfigRevision::new(1).unwrap())
                .await
                .unwrap();
        assert!(generation.is_ready());
        // 同一代次使用同一份账号目录，启停与撤权由每次调度及执行复核读取
        let accounts = ports
            .accounts
            .lock()
            .unwrap()
            .iter()
            .map(|account| ProviderAccountId::new(&account.account_id).unwrap())
            .collect();
        Self {
            runtime,
            generation,
            ports,
            accounts,
            marker,
            _cache: cache,
            _markers: markers,
        }
    }

    async fn start(
        &self,
        call: Call<'_>,
        body: RawHttpPayload,
    ) -> Result<ProviderStream, ProviderError> {
        call.start(
            &self.runtime,
            self.generation.clone(),
            self.accounts.iter().cloned(),
            body,
        )
        .await
    }

    fn calls(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.marker)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn payload(bytes: &'static [u8]) -> RawHttpPayload {
    RawHttpPayload::new("provider-http", Bytes::from_static(bytes)).unwrap()
}

async fn finish(mut stream: ProviderStream) -> Vec<GatewayEvent> {
    let mut facts = vec![];
    while let Some(event) = stream.next().await {
        facts.extend_from_slice(event.unwrap().canonical_facts());
    }
    assert!(matches!(facts.last(), Some(GatewayEvent::Completed(_))));
    facts
}

#[tokio::test]
async fn custom_operation_prices_a_binary_upload_without_model_or_account() {
    let price = json!({"kind":"plugin","configuration":{"per_file":"0.125"}});
    let data = json!({"parts":3,"attributes":{"format":"binary"},"cost_usd":"999"});
    let config = config(
        json!([{"method":"PATCH","path":"/files/{name}","operation":"files.append","price":price}]),
        json!({"files.append":{"echo":true,"status":202,"headers":[["x-job","first"],["x-job","second"]],"cost_usd":"0.125","provider_data":data}}),
    );
    let fixture = Fixture::new(config, 0).await;
    let mut call = Call::new("PATCH", "/files/demo");
    call.query = Some("tag=one&tag=two%20words".into());
    call.headers = vec![
        ProviderHttpHeader::new("X-Test", Bytes::from_static(b"one")),
        ProviderHttpHeader::new("X-Test", Bytes::from_static(&[0xff, 0x80])),
    ];
    let body = payload(&[0x01, 0x00]).with_upload(Box::pin(stream::iter([
        Ok(Bytes::from_static(&[0x80, 0xff])),
        Ok(Bytes::from_static(b"last")),
    ])));
    let mut result = fixture.start(call, body).await.unwrap();
    assert!(result.metadata().account_id().is_none());
    assert!(result.metadata().upstream_model().is_none());
    assert!(!fixture.marker.exists());
    let mut head_seen = false;
    let mut output = vec![];
    let mut facts = vec![];
    while let Some(event) = result.next().await {
        let event = event.unwrap();
        if let Some((status, headers)) = event.endpoint_head() {
            assert!(!head_seen);
            head_seen = true;
            assert_eq!(status, 202);
            let headers: Vec<_> = headers
                .iter()
                .map(|h| (h.name(), h.value().as_ref()))
                .collect();
            assert_eq!(
                headers,
                [
                    ("x-job", b"first".as_slice()),
                    ("x-job", b"second".as_slice())
                ]
            );
        }
        if let Some(wire) = event.wire_event() {
            assert!(head_seen);
            output.extend_from_slice(wire.raw_http_body_bytes().unwrap());
        }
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
    assert_eq!(output, b"\x01\x00\x80\xfflast");
    let [
        GatewayEvent::Started(_),
        GatewayEvent::CalculatedCost(cost),
        GatewayEvent::Completed(_),
    ] = facts.as_slice()
    else {
        panic!("expected one charge")
    };
    assert_eq!(cost.total().amount().scaled(), 1_250_000_000);
    let calls = fixture.calls();
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(call["operation"], "files.append");
    assert_eq!(call["method"], "PATCH");
    assert_eq!(call["path"], "/files/demo");
    assert_eq!(call["parameters"], json!({"name":"demo"}));
    assert_eq!(call["query"], "tag=one&tag=two%20words");
    assert_eq!(call["test_headers"], json!([b"one", [255, 128]]));
    assert_eq!(call["price"], price);
    assert_eq!(call["streaming"], true);
    assert!(fixture.ports.binding_calls().is_empty());
    assert!(
        call["account"].is_null()
            && call["model"].is_null()
            && call["credential_matches"].is_null()
    );
    assert_eq!(fixture.ports.account_reads.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.ports.credential_reads.load(Ordering::SeqCst), 0);
    assert!(fixture.ports.lease_batches.lock().unwrap().is_empty());
    assert!(fixture.ports.checks.lock().unwrap().is_empty());
    fixture.runtime.shutdown().await;
}

#[tokio::test]
async fn unpersistable_endpoint_data_leaves_the_charge_and_completion_intact() {
    let config = config(
        json!([{"method":"POST","path":"/tasks","operation":"tasks.start","price":{"kind":"plugin","configuration":{}}}]),
        json!({"tasks.start":{"cost_usd":"0.125","provider_data":{"items":[{"id":"a\0b"}]}}}),
    );
    let fixture = Fixture::new(config, 0).await;
    let mut result = fixture
        .start(Call::new("POST", "/tasks"), payload(b""))
        .await
        .unwrap();
    let mut facts = Vec::new();
    while let Some(event) = result.next().await {
        let event = event.unwrap();
        assert!(event.response_observation().is_none());
        facts.extend_from_slice(event.canonical_facts());
    }
    assert!(matches!(
        facts.as_slice(),
        [GatewayEvent::Started(_), GatewayEvent::CalculatedCost(cost), GatewayEvent::Completed(_)]
            if cost.total().amount().scaled() == 1_250_000_000
    ));
    fixture.runtime.shutdown().await;
}

#[tokio::test]
async fn websocket_preserves_message_boundaries_empty_frames_and_binary_payloads() {
    let config = config(
        json!([{"method":"GET","path":"/realtime","operation":"voice.live","websocket":true}]),
        json!({"voice.live":{"echo":true}}),
    );
    let fixture = Fixture::new(config, 0).await;
    let mut call = Call::new("GET", "/realtime");
    call.websocket = true;
    let messages = [
        Bytes::from_static("\u{1}你好".as_bytes()),
        Bytes::from_static(&[2, 0, 255, 1]),
        Bytes::from_static(&[1]),
        Bytes::from_static(&[2]),
    ];
    let upload = stream::iter(messages.clone().into_iter().map(Ok));
    let body = payload(b"").with_upload(Box::pin(upload));
    let mut result = fixture.start(call, body).await.unwrap();
    let mut received = vec![];
    let mut facts = vec![];
    while let Some(event) = result.next().await {
        let event = event.unwrap();
        assert!(event.endpoint_head().is_none());
        if let Some(wire) = event.wire_event() {
            received.push(wire.raw_http_body_bytes().unwrap().clone());
        }
        facts.extend_from_slice(event.canonical_facts());
    }
    assert_eq!(received, messages);
    assert!(matches!(
        facts.as_slice(),
        [GatewayEvent::Started(_), GatewayEvent::Completed(_)]
    ));
    let calls = fixture.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["websocket"], true);
    assert_eq!(calls[0]["operation"], "voice.live");
    fixture.runtime.shutdown().await;
}

#[tokio::test]
async fn task_poll_requires_the_creating_key_and_its_original_enabled_account() {
    let config = config(
        json!([
            {"method":"POST","path":"/tasks","operation":"videos.create","account":"schedule"},
            {"method":"GET","path":"/tasks/{task}","operation":"videos.get","account":{"bound":{"parameter":"task"}}}
        ]),
        json!({
            "videos.create":{"binding":{"kind":"bind","task_id":"job-1","ttl_seconds":37}},
            "videos.get":{"body":"ready","cost_usd":"0"}
        }),
    );
    let fixture = Fixture::new(config, 2).await;
    fixture.ports.accounts.lock().unwrap()[0].enabled = false;
    let create = fixture
        .start(Call::new("POST", "/tasks"), payload(b""))
        .await
        .unwrap();
    assert_eq!(create.metadata().account_id().unwrap().as_str(), "acct_002");
    assert!(create.metadata().upstream_model().is_none());
    assert_eq!(fixture.ports.binding_count(), 0);
    assert_eq!(fixture.ports.active_leases(), 1);
    // 未配置价格且未报额的调用保留未知金额，显式免费的查询则记录零费用
    assert!(matches!(
        finish(create).await.as_slice(),
        [GatewayEvent::Started(_), GatewayEvent::Completed(_)]
    ));
    assert_eq!(fixture.ports.active_leases(), 0);
    assert_eq!(fixture.ports.binding_count(), 1);

    fixture.ports.accounts.lock().unwrap()[0].enabled = true;
    let poll = || Call::new("GET", "/tasks/job-1");
    let mut other_key = poll();
    other_key.key = "key-two";
    let Err(error) = fixture.start(other_key, payload(b"")).await else {
        panic!("a second key used another key's task")
    };
    assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
    fixture.ports.accounts.lock().unwrap()[1].enabled = false;
    let Err(error) = fixture.start(poll(), payload(b"")).await else {
        panic!("a disabled task owner was silently replaced")
    };
    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    assert_eq!(fixture.ports.active_leases(), 0);
    assert_eq!(fixture.ports.credential_reads.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.calls().len(), 1);

    fixture.ports.accounts.lock().unwrap()[1].enabled = true;
    let poll = fixture.start(poll(), payload(b"")).await.unwrap();
    assert_eq!(poll.metadata().account_id().unwrap().as_str(), "acct_002");
    let facts = finish(poll).await;
    let [
        GatewayEvent::Started(_),
        GatewayEvent::CalculatedCost(cost),
        GatewayEvent::Completed(_),
    ] = facts.as_slice()
    else {
        panic!("expected an explicitly free query")
    };
    assert_eq!(cost.total().amount().scaled(), 0);
    assert_eq!(
        fixture.ports.binding_calls(),
        [Bind(37), Lookup, Lookup, Lookup]
    );
    assert_eq!(fixture.ports.binding_count(), 1);
    assert_eq!(fixture.ports.active_leases(), 0);
    let calls = fixture.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["parameters"], json!({"task":"job-1"}));
    for call in calls {
        assert_eq!(call["key"], "key-one");
        assert_eq!(call["account"], "acct_002");
        assert_eq!(call["credential_matches"], true);
        assert!(call["model"].is_null());
    }
    assert!(
        fixture
            .ports
            .checks
            .lock()
            .unwrap()
            .iter()
            .all(|check| check.model_id.is_none())
    );
    fixture.runtime.shutdown().await;
}

#[tokio::test]
async fn worker_exit_after_first_download_chunk_releases_lease_and_cannot_replay() {
    let signals = tempfile::tempdir().unwrap();
    let exit = signals.path().join("exit");
    let config = config(
        json!([{"method":"GET","path":"/files","operation":"files.fetch","account":"schedule"}]),
        json!({"files.fetch":{"body":"first","exit_signal":exit}}),
    );
    let fixture = Fixture::new(config, 1).await;
    let mut result = fixture
        .start(Call::new("GET", "/files"), payload(b""))
        .await
        .unwrap();
    let event = result.next().await.unwrap().unwrap();
    assert_eq!(event.endpoint_head().unwrap().0, 200);
    assert_eq!(
        event
            .wire_event()
            .unwrap()
            .raw_http_body_bytes()
            .unwrap()
            .as_ref(),
        b"first"
    );
    assert_eq!(fixture.ports.active_leases(), 1);
    std::fs::write(exit, b"").unwrap();
    let error = result.next().await.unwrap().unwrap_err();
    assert!(error.retry_is_prohibited());
    assert_eq!(error.send_state(), UpstreamSendState::Ambiguous);
    drop(result);
    assert_eq!(fixture.calls().len(), 1);
    assert_eq!(fixture.ports.active_leases(), 0);
    assert_eq!(fixture.ports.binding_count(), 0);
    fixture.runtime.shutdown().await;
}

#[tokio::test]
async fn trailing_chunk_keeps_the_charge_but_rejects_completion_and_binding() {
    let config = config(
        json!([{"method":"POST","path":"/tasks","operation":"tasks.start","account":"schedule","price":{"kind":"plugin","configuration":{}}}]),
        json!({"tasks.start":{
            "cost_usd":"0.125","binding":{"kind":"bind","task_id":"never","ttl_seconds":1},
            "after_complete":true,"provider_data":{"attempt":1}
        }}),
    );
    let fixture = Fixture::new(config, 1).await;
    let mut result = fixture
        .start(Call::new("POST", "/tasks"), payload(b""))
        .await
        .unwrap();
    let mut error = result.next().await.unwrap().unwrap_err();
    assert_eq!(error.kind(), ProviderErrorKind::Protocol);
    assert!(error.retry_is_prohibited());
    let events = error.take_atomic_client_events();
    let facts = events
        .iter()
        .flat_map(|event| event.canonical_facts())
        .collect::<Vec<_>>();
    let [GatewayEvent::CalculatedCost(cost)] = facts.as_slice() else {
        panic!("expected the charge alone")
    };
    assert_eq!(cost.total().amount().scaled(), 1_250_000_000);
    assert!(events.iter().all(|event| event.wire_event().is_none()));
    let observation = events
        .iter()
        .find_map(|event| event.response_observation())
        .unwrap();
    assert_eq!(
        observation.provider_metadata().unwrap().as_json(),
        r#"{"attempt":1}"#
    );
    drop(result);
    assert_eq!(fixture.ports.binding_count(), 0);
    assert!(fixture.ports.binding_calls().is_empty());
    assert_eq!(fixture.ports.active_leases(), 0);
    assert_eq!(fixture.calls().len(), 1);
    fixture.runtime.shutdown().await;
}

#[tokio::test]
async fn failed_authorization_before_first_poll_keeps_endpoint_credentials_and_upload_in_host() {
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
        let config = config(
            json!([{"method":"POST","path":"/files","operation":"files.upload","account":"schedule"}]),
            json!({"files.upload":{"echo":true}}),
        );
        let fixture = Fixture::new(config, 1).await;
        let body = payload(b"").with_upload(Box::pin(stream::poll_fn(|_| {
            panic!("revoked upload was read")
        })));
        let mut result = fixture
            .start(Call::new("POST", "/files"), body)
            .await
            .unwrap();
        assert_eq!(fixture.ports.active_leases(), 1);
        assert_eq!(fixture.ports.credential_reads.load(Ordering::SeqCst), 1);
        *fixture.ports.authorization_failure.lock().unwrap() = Some(failure);
        let error = result.next().await.unwrap().unwrap_err();
        assert_eq!(error.kind(), expected);
        assert!(error.retry_is_prohibited());
        assert_eq!(error.send_state(), UpstreamSendState::NotSent);
        assert_eq!(fixture.ports.checks.lock().unwrap().len(), 2);
        assert_eq!(fixture.ports.active_leases(), 0);
        assert!(!fixture.marker.exists());
        fixture.runtime.shutdown().await;
    }
}

#[tokio::test]
async fn missing_endpoint_price_report_preserves_the_observed_send_state() {
    for (managed, expected) in [
        (true, UpstreamSendState::NotSent),
        (false, UpstreamSendState::Ambiguous),
    ] {
        let mut config = config(
            json!([{"method":"POST","path":"/files","operation":"files.upload","account":"schedule","price":{"kind":"plugin","configuration":{}}}]),
            json!({"files.upload":{}}),
        );
        if managed {
            config["provider_registration"]["upstream"] = provider_config("https://unused.invalid")
                ["provider_registration"]["upstream"]
                .clone();
        }
        let fixture = Fixture::new(config, 1).await;
        let mut result = fixture
            .start(Call::new("POST", "/files"), payload(b""))
            .await
            .unwrap();
        let error = result.next().await.unwrap().unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Protocol);
        assert_eq!(error.send_state(), expected);
        assert!(error.retry_is_prohibited());
        assert_eq!(fixture.calls().len(), 1);
        assert_eq!(fixture.ports.active_leases(), 0);
        fixture.runtime.shutdown().await;
    }
}

#[tokio::test]
async fn custom_operation_uses_actual_model_and_prefers_declared_endpoint_price() {
    let mut config = provider_config("https://unused.invalid");
    let registration = &mut config["provider_registration"];
    registration["upstream"] = Value::Null;
    registration["models"][0]["operations"] = json!(["generate", "audio.dub"]);
    let price = json!({
        "kind":"tokens","input_per_million":"2","output_per_million":"3","cached_input_per_million":"1"
    });
    registration["endpoints"] = json!([
        {"method":"POST","path":"/dub","operation":"audio.dub","model":"$model","account":"schedule","price":price},
        {"method":"POST","path":"/default","operation":"audio.dub","model":"chat","account":"schedule"}
    ]);
    config["endpoint_results"] =
        json!({"audio.dub":{"usage":{"input_tokens":7,"output_tokens":2}}});
    let fixture = Fixture::new(config, 1).await;
    for (path, model, expected) in [
        ("/dub", Some("p-team-a/chat"), 200_000),
        ("/default", None, 110_000),
    ] {
        let mut call = Call::new("POST", path);
        call.model = model;
        let stream = fixture.start(call, payload(b"")).await.unwrap();
        assert_eq!(
            stream.metadata().upstream_model().unwrap().as_str(),
            "chat-v2"
        );
        let facts = finish(stream).await;
        let [
            GatewayEvent::Started(_),
            GatewayEvent::Usage(_),
            GatewayEvent::CalculatedCost(cost),
            GatewayEvent::Completed(_),
        ] = facts.as_slice()
        else {
            panic!("expected a single cost from reported usage")
        };
        assert_eq!(cost.total().amount().scaled(), expected);
        assert_eq!(fixture.ports.active_leases(), 0);
    }
    let calls = fixture.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["price"], price);
    assert_eq!(calls[1]["price"]["input_per_million"], "1");
    assert!(
        calls
            .iter()
            .all(|call| call["operation"] == "audio.dub" && call["model"] == "chat-v2")
    );
    {
        let checks = fixture.ports.checks.lock().unwrap();
        assert_eq!(checks.len(), 4);
        assert!(
            checks
                .iter()
                .all(|check| check.model_id.as_deref() == Some("chat-v2"))
        );
    }
    fixture.runtime.shutdown().await;
}
