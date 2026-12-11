//! 验证 Chat 工具别名经实际出站、流式与 JSON 响应保持名称和调用关联

use super::*;
use gateway_core::event::{ProtocolWireEvent, ProviderEvent};
use gateway_protocol::chat_completions::ChatAccumulator;
use sha2::{Digest as _, Sha256};

#[tokio::test]
async fn chat_tool_aliases_preserve_pairing_names_and_account_boundaries() {
    let long_id = format!("call_{}", "x".repeat(102));
    let mut collision_id = format!("call_{}", hex::encode(Sha256::digest(long_id.as_bytes())));
    collision_id.truncate(64);
    let long_custom_id = "调用".repeat(40);
    let long_name = format!("tool_{}", "x".repeat(80));
    let arguments = json!({"tool_name":"mcp.server/tool","call_id":long_id}).to_string();
    let schema = json!({"type":"object","properties":{"mcp.server/tool":{"type":"string"}}});
    for api_key in [false, true] {
        for streaming in [false, true] {
            let server = MockServer::start().await;
            let store = Arc::new(MemoryAccountStore::default());
            if api_key {
                store
                    .seed_api_key(
                        "acct_provider_contract",
                        server.uri(),
                        provider_openai::credential::ResponsesTransport::Http,
                    )
                    .await;
            } else {
                create_account(&store, "acct_provider_contract").await;
            }
            Mock::given(method("POST"))
                .and(path(if api_key { "/responses" } else { "/codex/responses" }))
                .respond_with(|request: &wiremock::Request| {
                    let body = captured_request_body(request);
                    let output = json!([
                        {"type":"function_call","id":"fc_new","call_id":"call_new","name":body["tools"][0]["name"],"arguments":"{}","status":"completed"},
                        {"type":"custom_tool_call","id":"ctc_new","call_id":"custom_new","name":body["tools"][2]["name"],"input":"raw input","status":"completed"}
                    ]);
                    let mut events = vec![json!({"type":"response.created","response":{"id":"r_tools","model":"gpt-5.4","status":"in_progress"}})];
                    for (index, item) in output.as_array().unwrap().iter().enumerate() {
                        events.push(json!({"type":"response.output_item.added","output_index":index,"item":item}));
                        events.push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
                    }
                    events.push(json!({"type":"response.completed","response":{
                        "id":"r_tools","model":"gpt-5.4","status":"completed","output":output,
                        "usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}
                    }}));
                    let sse = events.iter().map(|event| format!("data: {event}\n\n")).collect::<String>();
                    ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
                })
                .expect(1)
                .mount(&server).await;
            let body = json!({
                "model":"gpt-5.4","stream":streaming,
                "tools":[
                    {"type":"function","function":{"name":"mcp.server/tool","parameters":schema}},
                    {"type":"function","function":{"name":"mcp_server_tool"}},
                    {"type":"custom","custom":{"name":"mcp/server/tool"}},
                    {"type":"function","function":{"name":long_name}}
                ],
                "tool_choice":{"type":"allowed_tools","allowed_tools":{"mode":"auto","tools":[
                    {"type":"function","function":{"name":"mcp.server/tool"}},
                    {"type":"custom","custom":{"name":"mcp/server/tool"}}
                ]}},
                "messages":[
                    {"role":"assistant","tool_calls":[
                        {"type":"function","id":long_id,"function":{"name":"mcp.server/tool","arguments":arguments}},
                        {"type":"function","id":collision_id,"function":{"name":"mcp_server_tool","arguments":"{}"}},
                        {"type":"custom","id":long_custom_id,"custom":{"name":"mcp/server/tool","input":"raw history"}}
                    ]},
                    {"role":"tool","tool_call_id":long_id,"content":"first"},
                    {"role":"tool","tool_call_id":collision_id,"content":"second"},
                    {"role":"tool","tool_call_id":long_custom_id,"content":"third"},
                    {"role":"tool","name":"mcp.server/tool","namespace":"agent","content":"independent"},
                    {"role":"user","content":"continue"}
                ]
            });
            let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object("chat_completions", body.as_object().unwrap().clone())
                    .unwrap()
                    .with_context(Map::from_iter([("use_websocket".into(), json!(false))])),
            ));
            let mut stream = provider_with_base_url(&store, server.uri())
                .execute(
                    planned_request("openai", operation),
                    context("req_chat_tools", CancellationToken::new()),
                )
                .await
                .unwrap();
            let mut accumulator = ChatAccumulator::default();
            while let Some(event) = stream.next().await {
                let event = event.unwrap();
                let terminal = event
                    .canonical_facts()
                    .iter()
                    .any(|fact| matches!(fact, GatewayEvent::Completed(_)));
                for event in stream.translate_native_response(event, terminal).unwrap() {
                    if let Some(wire) = event.wire_event() {
                        accumulator.push(wire.data()).unwrap();
                    }
                }
            }
            let result = accumulator.finish().unwrap();
            assert_eq!(
                result["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
                "mcp.server/tool"
            );
            assert_eq!(
                result["choices"][0]["message"]["tool_calls"][1]["custom"]["name"],
                "mcp/server/tool"
            );
            assert_eq!(
                result["choices"][0]["message"]["tool_calls"][1]["custom"]["input"],
                "raw input"
            );
            let requests = server.received_requests().await.unwrap();
            let sent = captured_request_body(&requests[0]);
            assert_eq!(sent["tools"][0]["parameters"], schema);
            assert_eq!(sent["input"][0]["arguments"], arguments);
            assert_eq!(sent["input"][6]["namespace"], "agent");
            assert!(sent["input"][6].get("call_id").is_none());
            let ids = [&long_id, &collision_id, &long_custom_id];
            let mut distinct_ids = BTreeSet::new();
            let mut distinct_names = BTreeSet::new();
            for (index, original_id) in ids.into_iter().enumerate() {
                let id = sent["input"][index]["call_id"].as_str().unwrap();
                assert_eq!(id, sent["input"][index + 3]["call_id"]);
                assert!(distinct_ids.insert(id));
                let name = sent["tools"][index]["name"].as_str().unwrap();
                assert_eq!(name, sent["input"][index]["name"]);
                assert!(distinct_names.insert(name));
                if index == 1 {
                    assert_eq!(id, original_id);
                } else {
                    assert!(id.len() <= 64);
                    assert_ne!(id, original_id);
                }
                if api_key {
                    assert_eq!(
                        name,
                        ["mcp.server/tool", "mcp_server_tool", "mcp/server/tool"][index]
                    );
                } else {
                    assert!(name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')));
                }
            }
            assert_eq!(sent["input"][6]["name"], sent["tools"][0]["name"]);
            assert_eq!(
                sent["tool_choice"]["tools"][0]["name"],
                sent["tools"][0]["name"]
            );
            assert_eq!(
                sent["tool_choice"]["tools"][1]["name"],
                sent["tools"][2]["name"]
            );
            assert_eq!(sent["tools"][1]["name"], "mcp_server_tool");
            assert_eq!(sent["tools"][3]["name"], long_name);
            server.verify().await;
        }
    }
}

#[tokio::test]
async fn complete_json_restores_oauth_tool_names_for_each_chat_delivery() {
    for streaming in [false, true] {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_provider_contract").await;
        let request = json!({"model":"gpt-5.4","stream":streaming,"messages":[{"role":"user","content":"hello"}],
            "tools":[{"type":"function","function":{"name":"工具.lookup"}}]});
        let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
            ProtocolPayload::json_object("chat_completions", request.as_object().unwrap().clone())
                .unwrap(),
        ));
        let mut stream = provider_with_base_url(&store, server.uri())
            .execute(
                planned_request("openai", operation),
                context("req_tool_json", CancellationToken::new()),
            )
            .await
            .unwrap();
        let response = json!({"id":"r","object":"response","model":"gpt-5.4","status":"completed",
            "output":[{"type":"function_call","id":"fc_1","call_id":"call_1","name":"___lookup","arguments":"{}"}],
            "usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}});
        let wire =
            ProtocolWireEvent::raw_json("openai", serde_json::to_vec(&response).unwrap().into())
                .unwrap();
        let events = stream
            .translate_native_response(ProviderEvent::wire(wire), true)
            .unwrap();
        let mut accumulator = ChatAccumulator::default();
        for wire in events.iter().filter_map(|event| event.wire_event()) {
            if let Some(raw) = wire.raw_json_body() {
                let result: Value = serde_json::from_slice(raw).unwrap();
                assert_eq!(
                    result["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
                    "工具.lookup"
                );
            } else {
                accumulator.push(wire.data()).unwrap();
            }
        }
        if streaming {
            let result = accumulator.finish().unwrap();
            assert_eq!(
                result["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
                "工具.lookup"
            );
        }
    }
}
