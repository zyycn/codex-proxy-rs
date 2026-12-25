//! HTTP 全量历史在池化 WS 上的连续增量、分支与身份隔离

use super::*;

#[tokio::test]
async fn http_history_follows_completed_output_on_its_own_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let tool = json!({"type":"function_call","id":"fc","status":"completed","name":"lookup","call_id":"c","arguments":"{}"});
    let message = json!({"type":"message","id":"msg","role":"assistant","content":[{"type":"output_text","text":"ok","annotations":[],"logprobs":[]}]});
    let reasoning =
        json!({"type":"reasoning","id":"rs","encrypted_content":"ciphertext","summary":[]});
    let (frames, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn({
        let mut tool = tool.clone();
        tool["metadata"] = json!({"turn_id":"turn"});
        tool["internal_chat_message_metadata_passthrough"] = json!({"turn_id":"turn"});
        let mut message = message.clone();
        message["metadata"] = json!({"turn_id":"turn"});
        let mut reasoning = reasoning.clone();
        reasoning["content"] = json!([]);
        async move {
            // 更换会话池键后在另一条连接上从全量重新开始
            for turns in [0..6, 6..16] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut ws = accept_codex_test_websocket(socket).await;
                for turn in turns {
                    let frame = ws.next().await.unwrap().unwrap().into_text().unwrap();
                    frames
                        .send(serde_json::from_str::<Value>(&frame).unwrap())
                        .unwrap();
                    let output = if turn == 0 {
                        for (index, item) in [&reasoning, &tool].into_iter().enumerate() {
                            for event in ["response.output_item.added", "response.output_item.done"]
                            {
                                let event = json!({"type":event,"item":item,"output_index":index});
                                ws.send(Message::Text(event.to_string().into()))
                                    .await
                                    .unwrap();
                            }
                        }
                        json!([])
                    } else if turn == 14 {
                        json!([])
                    } else {
                        json!([message])
                    };
                    if turn == 6 {
                        // 终态只列出一项，但先前已开始两项，下一轮须重新建立基线
                        for index in 0..2 {
                            let added = json!({"type":"response.output_item.added","output_index":index,"item":message});
                            ws.send(Message::Text(added.to_string().into()))
                                .await
                                .unwrap();
                        }
                    }
                    let terminal = json!({"type":"response.completed","response":{
                        "id":format!("resp_{turn}"),"output":output
                    }});
                    ws.send(Message::Text(terminal.to_string().into()))
                        .await
                        .unwrap();
                }
            }
        }
    });
    let backend = CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        format!("http://{addr}"),
        test_wire_profile(),
    )
    .with_websocket_pool(Arc::new(CodexWebSocketPool::default()));

    let mut history = vec![json!({"role":"user","content":"start"})];
    for turn in 0..16 {
        let next = json!({"role":"user","content":format!("turn {turn}")});
        match turn {
            0 => {}
            1 => {
                history.push(reasoning.clone());
                history.push(tool.clone());
                history.push(json!({"type":"function_call_output","call_id":"c","output":"found",
                    "internal_chat_message_metadata_passthrough":{"turn_id":"one","executed_tool_calls":[
                        {"name":"lookup","arguments":{},"tool_result_metadata":{"revision":1}}
                    ]}
                }));
            }
            _ => {
                let mut replay = message.clone();
                match turn {
                    // 采样输出可带回服务端元数据，正文变化则属于历史分支
                    9 => replay["metadata"] = json!({"turn_id":"turn"}),
                    10 => replay["metadata"] = json!({"turn_id":"edited"}),
                    11 => replay["content"][0]["text"] = json!("edited"),
                    _ => {}
                }
                if turn != 15 {
                    history.push(replay);
                }
                if turn != 12 {
                    history.push(next);
                }
            }
        }
        if turn == 2 {
            history[3]["internal_chat_message_metadata_passthrough"]["turn_id"] = json!("two");
        }
        if turn == 13 {
            history[3]["internal_chat_message_metadata_passthrough"]["executed_tool_calls"][0]["tool_result_metadata"]
                ["revision"] = json!(2);
        }
        if turn == 3 {
            history[0]["content"] = json!("edited");
        }
        let instructions = if turn < 4 { "original" } else { "changed" };
        // 重放时保留旧断点，在全量帧和增量帧上验证出站改写不会污染回退正文
        let mut input = history.clone();
        input[0]["prompt_cache_breakpoint"] = json!({"type":"auto"});
        if turn >= 1 {
            input[3]["prompt_cache_breakpoint"] = json!({"type":"auto"});
        }
        let mut body = codex_request_body("model", instructions, input);
        body.insert("client_extension".into(), json!(turn));
        if turn >= 14 {
            body.insert("tools".into(), json!([{"type":"function","name":"other"}]));
        }
        let mut request = CodexResponsesRequest::from_body(body);
        request.client_api_key_id = Some(if turn < 5 { "key-a" } else { "key-b" }.into());
        request.local_conversation_id = Some(if turn < 6 { "session" } else { "other" }.into());
        let original = serde_json::to_vec(request.body()).unwrap();
        let trace = gateway_core::diagnostics::TraceContext::new("req");
        let response = backend
            .create_response_stream_with_pool_account(
                &mut request,
                request_context("req", Some("acct")).with_trace(&trace),
                None,
            )
            .await
            .unwrap();
        // 即使池化续接已省略前缀，后续 HTTP 回退仍持有完整、顺序不变的输入和工具
        assert_eq!(serde_json::to_vec(request.body()).unwrap(), original);
        collect_backend_response(response, Instant::now())
            .await
            .unwrap();
        let sent = seen.recv().await.unwrap();
        let snapshot = trace.snapshot().unwrap();
        let outbound = &snapshot["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["stage"] == "provider.request.outbound")
            .unwrap()["data"];
        assert_eq!(
            outbound["input"]["items"],
            sent["input"].as_array().unwrap().len(),
            "turn {turn}"
        );
        if matches!(turn, 1 | 2 | 4 | 8 | 9 | 10 | 12 | 15) {
            assert_eq!(sent["previous_response_id"], format!("resp_{}", turn - 1));
            let delta = if turn == 12 {
                json!([])
            } else {
                json!([history.last().unwrap()])
            };
            assert_eq!(sent["input"], delta, "turn {turn}");
            assert_eq!(outbound["hasPreviousResponse"], true);
            assert_eq!(outbound["input"]["reasoningItems"], 0);
            assert_eq!(
                outbound["input"].get("firstReasoningIndex"),
                Some(&Value::Null)
            );
        } else {
            assert!(sent.get("previous_response_id").is_none(), "turn {turn}");
            assert_eq!(sent["input"], json!(history));
            assert_eq!(outbound["hasPreviousResponse"], false);
            if turn > 0 {
                assert_eq!(outbound["input"]["reasoningItems"], 1);
                assert_eq!(outbound["input"]["firstReasoningIndex"], 1);
            }
        }
    }
    server.await.unwrap();
}
