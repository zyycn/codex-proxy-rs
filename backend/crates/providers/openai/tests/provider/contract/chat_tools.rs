//! 验证 Chat 工具别名、调用关联和多轮历史在实际出站与回填时保持一致

use super::*;
use gateway_core::engine::provider::ProviderStream;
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
            let mut request_context = Map::from_iter([("use_websocket".into(), json!(false))]);
            if streaming {
                request_context.insert(
                    "opaque_request_headers".into(),
                    json!([["x-codex-exclude", STANDARD.encode("tools")]]),
                );
            }
            let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object("chat_completions", body.as_object().unwrap().clone())
                    .unwrap()
                    .with_context(request_context),
            ));
            let stream = provider_with_base_url(&store, server.uri())
                .execute(
                    planned_request("openai", operation),
                    context("req_chat_tools", CancellationToken::new()),
                )
                .await
                .unwrap();
            let result = collect_chat(stream).await;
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
            let headers = &requests[0].headers;
            assert_eq!(headers.get_all("x-codex-exclude").iter().count(), 1);
            assert_eq!(
                headers["x-codex-exclude"],
                if streaming {
                    "tools"
                } else {
                    "tools,usage.attribution"
                }
            );
            assert_eq!(
                headers["x-codex-exclude-stream-fields"],
                "delta.sequence_number,reasoning.added.encrypted_content"
            );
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
                assert!(
                    name.bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                );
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

#[tokio::test]
async fn chat_history_requires_an_exact_prefix_and_one_replayable_output() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        provider_with_base_url(&store, format!("http://{}", listener.local_addr().unwrap()));
    let text = json!({"type":"message","role":"assistant","id":"msg_a","status":"completed","phase":"final_answer",
        "content":[{"type":"output_text","text":"answer","annotations":[],"logprobs":[]}]});
    let outputs = [
        json!([text]),
        json!([{"type":"function_call","id":"fc","status":"completed","name":"server_lookup","call_id":"a","arguments":"{}"}]),
        json!([text]),
        json!([text]),
        json!([text]),
        json!([{"type":"reasoning","id":"rs","summary":[],"encrypted_content":"opaque"},text]),
        json!([{"type":"message","role":"assistant","id":"msg_b","content":[{"type":"output_text","text":"first"}]},text]),
        json!([{"type":"message","role":"assistant","id":"msg_reply","content":[{"type":"refusal","refusal":"declined"}]}]),
        json!([text]),
        json!([text]),
    ];
    let turns = outputs.len();
    let (frames, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_codex_test_websocket(socket).await;
        for (turn, mut output) in outputs.into_iter().enumerate() {
            let frame = ws.next().await.unwrap().unwrap().into_text().unwrap();
            frames
                .send(serde_json::from_str::<Value>(&frame).unwrap())
                .unwrap();
            if turn == 0 || turn == 5 {
                // 覆盖只提供逐项完成事件的上游
                for (index, item) in output.as_array().unwrap().iter().enumerate() {
                    for kind in ["response.output_item.added", "response.output_item.done"] {
                        let event = json!({"type":kind,"output_index":index,"item":item});
                        ws.send(Message::Text(event.to_string().into()))
                            .await
                            .unwrap();
                    }
                }
                output = json!([]);
            }
            let completed = json!({"type":"response.completed","response":{
                "id":format!("resp_{turn}"),"model":"gpt-5.4","status":"completed","output":output,
                "usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}
            }});
            ws.send(Message::Text(completed.to_string().into()))
                .await
                .unwrap();
        }
    });

    let state = ProviderSessionState::new("openai", json!({
        "account_id":"acct_provider_contract","conversation_id":"chat","continuation_scope":"persisted"
    }).as_object().unwrap().clone()).unwrap();
    let mut messages = vec![
        json!({"role":"user","content":[{"type":"text","text":"start","prompt_cache_breakpoint":{"type":"auto"}}]}),
    ];
    for turn in 0..turns {
        match turn {
            3 => messages[0]["content"][0]["prompt_cache_breakpoint"]["type"] = json!("edited"),
            4 => messages[3]["tool_calls"][0]["function"]["arguments"] = json!(r#"{"x":1}"#),
            5 => messages[4]["content"] = json!("edited result"),
            _ => {}
        }
        let body = json!({"model":"gpt-5.4","stream":turn % 2 == 0,"messages":messages,
            "tools":[{"type":"function","function":{"name":"server.lookup"}}]});
        let payload =
            ProtocolPayload::json_object("chat_completions", body.as_object().unwrap().clone())
                .unwrap();
        let operation = Operation::Generate(
            GenerateRequest::from_protocol_payload(payload)
                .with_provider_session_state(state.clone()),
        );
        let stream = provider
            .clone()
            .execute(
                planned_request("openai", operation),
                context("req_chat_history", CancellationToken::new()),
            )
            .await
            .unwrap();
        let reply = collect_chat(stream).await["choices"][0]["message"].take();
        let sent = seen.recv().await.unwrap();
        // 断点只参与本地历史比较，修改旧断点后仍应发送完整输入
        assert!(
            sent.pointer("/input/0/content/0/prompt_cache_breakpoint")
                .is_none()
        );
        if matches!(turn, 1 | 2 | 9) {
            assert_eq!(
                sent["previous_response_id"],
                format!("resp_{}", turn - 1),
                "turn {turn}"
            );
            let delta = if turn == 2 {
                json!({"type":"function_call_output","call_id":"a","output":"first"})
            } else {
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]})
            };
            assert_eq!(sent["input"], json!([delta]));
        } else {
            assert!(sent.get("previous_response_id").is_none(), "turn {turn}");
            assert_eq!(
                sent["input"].as_array().unwrap().len(),
                messages.len(),
                "turn {turn}"
            );
        }
        messages.push(reply);
        if turn == 1 {
            assert_eq!(
                messages[3]["tool_calls"][0]["function"]["name"],
                "server.lookup"
            );
            messages.push(json!({"role":"tool","tool_call_id":"a","content":"first"}));
        } else if turn == 0 {
            // 仅新增消息带有新断点时，上一轮前缀仍然可以续接
            messages.push(json!({"role":"user","content":[{"type":"text","text":"next","prompt_cache_breakpoint":{"type":"auto"}}]}));
        } else {
            messages.push(json!({"role":"user","content":"next"}));
        }
    }
    server.await.unwrap();
}

async fn collect_chat(mut stream: ProviderStream) -> Value {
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
    accumulator.finish().unwrap()
}
