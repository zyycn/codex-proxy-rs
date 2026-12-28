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

#[tokio::test]
async fn parallel_http_histories_reuse_their_own_websockets_after_both_return() {
    assert_parallel_histories([None, None], [None, None]).await;
    let replay = json!({"type":"reasoning","summary":[],"encrypted_content":"cipher"});
    let mut output = replay.clone();
    output["id"] = json!("rs_first");
    // 两条分支收到相同输入时，第二条有更长的匹配历史
    assert_parallel_histories([None, Some(output.clone())], [None, Some(replay.clone())]).await;
    // 两条分支匹配长度相同，第二条无需省略 ID 即可精确匹配
    assert_parallel_histories(
        [Some(output.clone()), Some(replay.clone())],
        [Some(output), Some(replay)],
    )
    .await;
}

async fn assert_parallel_histories(outputs: [Option<Value>; 2], replays: [Option<Value>; 2]) {
    let shared_input = outputs[1].is_some();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (started, busy) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut first = accept_codex_test_websocket(socket).await;
        let _ = first.next().await.unwrap().unwrap();
        started.send(()).unwrap();
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut head = [0; 1];
        socket.peek(&mut head).await.unwrap();
        if head == *b"P" {
            let _ = read_http_request(&mut socket).await;
            write_completed_sse_response(&mut socket).await;
            return;
        }
        let mut second = accept_codex_test_websocket(socket).await;
        let frame = second.next().await.unwrap().unwrap().into_text().unwrap();
        let frame: Value = serde_json::from_str(&frame).unwrap();
        assert!(frame.get("previous_response_id").is_none());
        assert_eq!(frame["input"][1]["content"], "branch-b");
        let [a, b] = outputs;
        for (ws, id, output) in [(&mut second, "resp_b", b), (&mut first, "resp_a", a)] {
            if let Some(item) = output {
                let event =
                    json!({"type":"response.output_item.done","output_index":0,"item":item});
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
            ws.send(Message::Text(completed_websocket_response(id, 2, 1).into()))
                .await
                .unwrap();
        }
        // 先取第二条连接，避免仅按空闲顺序就能通过
        for (ws, id) in [(&mut second, "resp_b"), (&mut first, "resp_a")] {
            let frame = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let frame: Value = serde_json::from_str(&frame).unwrap();
            assert_eq!(frame["previous_response_id"], id);
            assert_eq!(frame["input"], json!([{"role":"user","content":"next"}]));
            assert_eq!(frame["client_extension"], "kept");
            ws.send(Message::Text(
                completed_websocket_response(&format!("{id}_next"), 3, 1).into(),
            ))
            .await
            .unwrap();
        }
        // 显式续接只能接手响应所属的第二条连接
        let frame = second.next().await.unwrap().unwrap().into_text().unwrap();
        let frame: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(frame["previous_response_id"], "resp_b_next");
        second
            .send(Message::Text(
                completed_websocket_response("resp_exact", 4, 1).into(),
            ))
            .await
            .unwrap();
    });
    let backend = CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        format!("http://{addr}"),
        test_wire_profile(),
    )
    .with_websocket_pool(Arc::new(CodexWebSocketPool::default()));
    let send = |branch: &'static str, follow: bool| {
        let backend = backend.clone();
        let replay = replays[usize::from(branch == "branch-b")].clone();
        async move {
            let content = if shared_input { "branch-b" } else { branch };
            let mut input = vec![
                json!({"role":"user","content":"shared"}),
                json!({"role":"user","content":content}),
            ];
            if follow {
                input.extend(replay);
                input.push(json!({"role":"user","content":"next"}));
            }
            let mut body = codex_request_body("model", "test", input);
            body.insert("client_extension".into(), json!("kept"));
            let mut request = CodexResponsesRequest::from_body(body);
            request.client_api_key_id = Some("client".into());
            request.local_conversation_id = Some("shared".into());
            let response = backend
                .create_response(&request, request_context(branch, Some("acct")))
                .await
                .unwrap();
            assert_eq!(response.transport, CodexBackendTransport::WebSocket);
        }
    };
    timeout(Duration::from_secs(5), async {
        let first = tokio::spawn(send("branch-a", false));
        busy.await.unwrap();
        send("branch-b", false).await;
        first.await.unwrap();
        send("branch-b", true).await;
        send("branch-a", true).await;
        let mut exact = codex_request(
            "model",
            "test",
            vec![json!({"role":"user","content":"exact"})],
        );
        exact.client_api_key_id = Some("client".into());
        exact.local_conversation_id = Some("shared".into());
        exact.set_previous_response_id(Some("resp_b_next".into()));
        exact.previous_response_scope = Some(PreviousResponseScope::ConnectionLocal);
        exact.downstream_websocket_connection_id = Some("downstream".into());
        let response = backend
            .create_response(&exact, request_context("exact", Some("acct")))
            .await
            .unwrap();
        assert_eq!(response.transport, CodexBackendTransport::WebSocket);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn parallel_http_histories_fall_back_with_full_input_after_busy_budget() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let budget = Duration::from_millis(120);
    let pool = Arc::new(CodexWebSocketPool::with_config(CodexWebSocketPoolConfig {
        fast_path_budget: budget,
        ..websocket_pool_config_for_tests(None)
    }));
    let client = CodexBackendClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        format!("http://{addr}"),
        test_wire_profile(),
    )
    .with_websocket_pool(pool.clone());
    let send = |branch: usize| {
        let client = client.clone();
        tokio::spawn(async move {
            let mut request = codex_request(
                "model",
                "test",
                vec![
                    json!({"role":"user","content":"shared"}),
                    json!({"role":"user","content":format!("branch-{branch}")}),
                ],
            );
            request.local_conversation_id = Some("shared".into());
            request.client_api_key_id = Some("client".into());
            client
                .create_response(&request, request_context("parallel", Some("acct")))
                .await
                .unwrap()
                .transport
        })
    };
    timeout(Duration::from_secs(5), async {
        let mut held = Vec::new();
        for index in 0..3 {
            let task = send(index);
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = accept_codex_test_websocket(socket).await;
            let _ = ws.next().await.unwrap().unwrap();
            held.push((ws, task));
        }
        let start = Instant::now();
        let overflow = send(3);
        let (mut socket, _) = listener.accept().await.unwrap();
        assert!(start.elapsed() >= budget);
        let request = read_http_request_with_body(&mut socket).await;
        assert!(request.starts_with(b"POST /codex/responses "));
        let separator = request
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap();
        let body = zstd::stream::decode_all(&request[separator + 4..]).unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert!(body.get("previous_response_id").is_none());
        assert_eq!(body["input"][0]["content"], "shared");
        assert_eq!(body["input"][1]["content"], "branch-3");
        write_completed_sse_response(&mut socket).await;
        assert_eq!(overflow.await.unwrap(), CodexBackendTransport::HttpSse);
        for (mut ws, task) in held {
            ws.send(Message::Text(
                completed_websocket_response("resp_held", 2, 1).into(),
            ))
            .await
            .unwrap();
            assert_eq!(task.await.unwrap(), CodexBackendTransport::WebSocket);
        }
        pool.shutdown().await;
    })
    .await
    .unwrap();
}
