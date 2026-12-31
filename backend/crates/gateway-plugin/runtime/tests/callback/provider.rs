//! 独立平台的资源归属、凭据与可选托管出站

use std::{sync::atomic::Ordering, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures::{SinkExt as _, StreamExt as _};
use gateway_admin::ports::{plugin_management::PluginManagement, plugins::PluginPreparation};
use gateway_plugin_sdk::call::{host, provider, upstream_adapter};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

use crate::{
    adapter::provider::execute,
    generation::{provider_config, setup_provider},
    support::provider::{ACCOUNT_ID, GROUP_ID},
};

#[tokio::test]
async fn management_preserves_resource_versions_and_can_contact_other_origins() {
    let server = MockServer::start().await;
    let other = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/quota"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&other)
        .await;
    let mut config = provider_config(&server.uri());
    config["provider_registration"]["models"][0]["account_ids"] = json!([ACCOUNT_ID]);
    let mut invalid_model = config["provider_registration"]["models"][0].clone();
    invalid_model["price"]["input_per_million"] = json!("bad");
    config["data_queries"] = json!([
        {"method":provider::LIST_PROVIDER_ACCOUNTS,"query":{}},
        {"method":provider::LIST_PROVIDER_GROUPS,"query":{}},
        {"method":provider::PROVIDER_MODELS,"query":{}},
        {"method":provider::PROVIDER_CREDENTIAL,"query":{"account_id":"acct_other","credential_revision":1}},
        {"method":provider::PROVIDER_CREDENTIAL,"query":{"account_id":ACCOUNT_ID,"credential_revision":2}},
        {"method":provider::DELETE_PROVIDER_ACCOUNT,"query":{"account_id":ACCOUNT_ID,"expected_revision":1}},
        {"method":provider::LIST_PROVIDER_ACCOUNTS,"query":{"instance_id":"other"}},
        {"method":provider::PUBLISH_PROVIDER_MODELS,"query":{"expected_revision":0,"models":[invalid_model]}},
        {"method":provider::SAVE_PROVIDER_ACCOUNT,"query":{
            "resource_key":"one","name":"One","enabled":true,"authentication_kind":"x-api-key",
            "max_concurrency":1,"requests_per_minute":1,"expected_revision":1,
            "credential":{"schema_version":1,"material":{"token":"fixture"}}
        }},
        {"method":host::HTTP_DO,"params":{"method":"GET","url":format!("{}/quota",other.uri())}}
    ]);
    let (_cache, store, runtime, ports) = setup_provider(config).await;
    let snapshot = store.snapshot.lock().unwrap().clone();
    let generation = PluginPreparation::prepare(&runtime, snapshot)
        .await
        .unwrap();
    let view = runtime.views(&generation).await.unwrap().remove(0);
    let mut request = super::dispatch::request();
    request.path = "facts".into();
    let response = runtime
        .handle(&generation, &view.target, request)
        .await
        .unwrap();
    let results: Vec<Value> = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(results[0][0]["account_id"], ACCOUNT_ID);
    assert!(results[0][0].get("credential").is_none());
    assert_eq!(results[1][0]["id"], GROUP_ID);
    assert_eq!(results[1][0]["key_count"], 1);
    assert_eq!(results[2], json!({"revision":0,"models":[]}));
    let codes: Vec<_> = results[3..9]
        .iter()
        .map(|item| item["error"].as_str().unwrap())
        .collect();
    assert_eq!(
        codes,
        [
            "conflict",
            "conflict",
            "conflict",
            "invalid_input",
            "invalid_input",
            "invalid_input",
        ]
    );
    assert_eq!(results[9]["status"], 200);
    assert_eq!(ports.credential_reads.load(Ordering::SeqCst), 2);
    assert!(server.received_requests().await.unwrap().is_empty());
    other.verify().await;
    drop(generation);
    runtime.shutdown().await;
}

#[tokio::test]
async fn management_round_trips_accounts_groups_and_catalog_with_revision_checks() {
    use crate::support::environment::Environment;
    let Some(environment) = Environment::create().await else {
        eprintln!("SKIP: plugin integration environment absent");
        return;
    };
    let native = environment.account(None).await;
    let group = environment.account_group_with_account(&native).await;
    let mut config = provider_config("https://provider.invalid");
    config["provider_registration"]["upstream"] = Value::Null;
    config["provider_registration"]["protocol"] = json!("custom.generate.v2");
    config["provider_registration"]["authentication_kinds"] = json!(["signed.v2"]);
    let create = json!({
        "resource_key":"owned","name":"Owned","enabled":true,"authentication_kind":"signed.v2",
        "max_concurrency":2,"requests_per_minute":9,
        "credential":{"schema_version":7,"material":{"tenant":"one","parts":[2,3]}}
    });
    let mut update = create.clone();
    update["credential"]["material"]["tenant"] = json!("two");
    let mut model = config["provider_registration"]["models"][0].clone();
    model["id"] = json!("renamed");
    model["max_output_tokens"] = json!(900);
    model["operations"] = json!([
        "generate",
        "search",
        "generate_image",
        "count_tokens",
        "vendor.Render-v2"
    ]);
    model["price"] = json!({"kind":"plugin","configuration":{"per_operation":"0.003"}});
    config["data_queries"] = json!([
        {"method":provider::SAVE_PROVIDER_ACCOUNT,"query":create},
        {"method":provider::SAVE_PROVIDER_ACCOUNT,"query_from_account":0,"query":update},
        {"method":provider::SAVE_PROVIDER_ACCOUNT,"query_from_account":0,"query":create},
        {"method":provider::CHANGE_PROVIDER_GROUPS,"query_from_account":1,
            "query":{"account_id":"$account","group_ids":[group.as_str()]}},
        {"method":provider::LIST_PROVIDER_ACCOUNTS,"query":{}},
        {"method":provider::PUBLISH_PROVIDER_MODELS,"query":{"expected_revision":0,"models":[model]}},
        {"method":provider::PUBLISH_PROVIDER_MODELS,"query":{"expected_revision":0,"models":[]}},
        {"method":provider::PROVIDER_MODELS,"query":{}},
        {"method":provider::CHANGE_PROVIDER_GROUPS,"query_from_account":3,
            "query":{"account_id":"$account","group_ids":[]}},
        {"method":provider::DELETE_PROVIDER_ACCOUNT,"query_from_account":3,"query":{"account_id":"$account"}},
        {"method":provider::PROVIDER_CREDENTIAL,"query_from_account":0,"expected_credential":create["credential"]},
        {"method":provider::PROVIDER_CREDENTIAL,"query_from_account":1,"expected_credential":update["credential"]},
        {"method":provider::DELETE_PROVIDER_ACCOUNT,"query_from_account":8,"query":{"account_id":"$account"}},
        {"method":provider::LIST_PROVIDER_ACCOUNTS,"query":{}}
    ]);
    let (runtime, core) = environment.plugin(config).await;
    let resources = gateway_admin::initialize_plugin_resources(
        environment.store.admin_ports().plugin_resources(),
        core.snapshot_control(),
    );
    runtime.bind_resource_ports(&resources).unwrap();
    let service = gateway_admin::PluginManagementService::new(
        runtime.clone(),
        environment.store.admin_ports().plugins(),
        core.snapshots(),
    );
    let view = service.views().await.unwrap().remove(0);
    let mut request = super::dispatch::request();
    request.path = "facts".into();
    let response = service.handle(&view.target, request).await.unwrap();
    let rows: Vec<Value> = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(rows[0]["credential_revision"], 1);
    assert_eq!(rows[1]["credential_revision"], 2);
    assert!(rows[1].get("credential").is_none());
    assert_eq!(rows[1]["account_id"], rows[0]["account_id"]);
    assert_eq!(rows[2]["error"], "conflict");
    assert_eq!(rows[3]["group_ids"], json!([group.as_str()]));
    assert_eq!(rows[4], json!([rows[3]]));
    let catalog: provider::ProviderCatalog = serde_json::from_value(rows[5].clone()).unwrap();
    assert_eq!(catalog.revision, 1);
    assert_eq!(
        catalog.models,
        vec![serde_json::from_value::<provider::ProviderModel>(model).unwrap()]
    );
    assert_eq!(rows[6]["error"], "conflict");
    assert_eq!(rows[7], rows[5]);
    assert_eq!(rows[8]["group_ids"], json!([]));
    assert_eq!(rows[9]["error"], "conflict");
    assert_eq!(rows[10]["error"], "conflict");
    assert_eq!(rows[11], true);
    assert!(rows[12].is_null());
    assert_eq!(rows[13], json!([]));
    drop((service, resources, core));
    runtime.shutdown().await;
    drop(runtime);
    environment.close().await;
}

fn execution_config(base: &str, transport: &str, callbacks: Value) -> Value {
    let mut config = provider_config(base);
    config["provider_registration"]["upstream"]["transport"] = json!(transport);
    config["upstream_callbacks"] = callbacks;
    config["upstream_events"] = json!([
        {"event":{"facts":[{"type":"started","id":"response-one","model":"chat-v2"}]}},
        {"event":{"facts":[{"type":"usage","usage":{"input_tokens":7,"output_tokens":2}},
            {"type":"completed","id":"response-one","model":"chat-v2","reason":"stop"}]}}
    ]);
    config
}

async fn finish(runtime: &gateway_plugin_runtime::PluginRuntime) {
    let mut stream = execute(runtime).await.unwrap();
    let mut events = 0;
    while let Some(event) = stream.next().await {
        event.unwrap();
        events += 1;
    }
    assert!(events >= 2);
}

#[tokio::test]
async fn execution_combines_generic_and_managed_requests_with_plugin_authentication() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/generate"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(3)
        .mount(&server)
        .await;
    let params = json!({"method":"POST","path":"/generate",
        "headers":[["Authorization",STANDARD.encode("Custom fixture")]]});
    let config = execution_config(
        &server.uri(),
        "http_json",
        json!([
            {"method":host::HTTP_DO,"params":{"method":"POST","url":format!("{}/generate",server.uri())},"body":"generic"},
            {"method":upstream_adapter::HTTP_DO,"params":params,"body":"first"},
            {"method":upstream_adapter::HTTP_DO_STREAM,"params":params,"body":"second"}
        ]),
    );
    let (_cache, _store, runtime, ports) = setup_provider(config).await;
    finish(&runtime).await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].body, b"generic");
    assert!(!requests[0].headers.contains_key("authorization"));
    assert_eq!(requests[1].body, b"first");
    assert_eq!(requests[2].body, b"second");
    for request in &requests[1..] {
        assert!(request.headers["authorization"] == "Custom fixture");
    }
    assert_eq!(ports.active_leases(), 0);
    runtime.shutdown().await;
}

#[tokio::test]
async fn self_managed_execution_uses_normal_http_without_a_managed_connection() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/generate"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .expect(1)
        .mount(&server)
        .await;
    let mut config = execution_config(
        "https://unused.invalid",
        "http_json",
        json!([
            {"method":provider::ENDPOINT_READ,"params":{},"expected_error_code":"permission_denied"},
            {"method":upstream_adapter::HTTP_DO,"params":{"method":"POST","path":"/generate","headers":[]},"expected_error_code":"permission_denied"},
            {"method":host::HTTP_DO_STREAM,"params":{"method":"POST","url":format!("{}/generate",server.uri()),
                "headers":[["x-custom",STANDARD.encode("signed")]]},"body":"self-managed"}
        ]),
    );
    config["provider_registration"]["upstream"] = Value::Null;
    let (_cache, _store, runtime, ports) = setup_provider(config).await;
    finish(&runtime).await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body, b"self-managed");
    assert!(requests[0].headers["x-custom"] == "signed");
    assert_eq!(ports.active_leases(), 0);
    runtime.shutdown().await;
}

#[tokio::test]
async fn managed_websocket_accepts_plugin_authentication_and_multiple_frames() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let open = json!({"path":"/generate","headers":[["x-api-key",STANDARD.encode("fixture")]]});
    let config = execution_config(
        &base,
        "websocket",
        json!([
            {"method":upstream_adapter::WEBSOCKET_OPEN,"params":open},
            {"method":upstream_adapter::WEBSOCKET_SEND,"params":{"kind":"text"},"body":"first"},
            {"method":upstream_adapter::WEBSOCKET_SEND,"params":{"kind":"text"},"body":"second"},
            {"method":upstream_adapter::WEBSOCKET_READ,"params":{}},
            {"method":upstream_adapter::WEBSOCKET_CLOSE,"params":{}}
        ]),
    );
    let (_cache, _store, runtime, ports) = setup_provider(config).await;
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws =
            tokio_tungstenite::accept_hdr_async(socket, |request: &http::Request<()>, response| {
                assert!(request.headers()["x-api-key"] == "fixture");
                assert!(!request.headers().contains_key("authorization"));
                Ok(response)
            })
            .await
            .unwrap();
        assert_eq!(
            ws.next().await.unwrap().unwrap(),
            Message::Text("first".into())
        );
        assert_eq!(
            ws.next().await.unwrap().unwrap(),
            Message::Text("second".into())
        );
        ws.send(Message::Text("{}".into())).await.unwrap();
        assert!(matches!(
            ws.next().await,
            None | Some(Err(_) | Ok(Message::Close(_)))
        ));
    });
    finish(&runtime).await;
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ports.active_leases(), 0);
    runtime.shutdown().await;
}
