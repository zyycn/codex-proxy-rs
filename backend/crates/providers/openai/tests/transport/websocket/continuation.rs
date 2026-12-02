//! HTTP 全量历史在池化 WS 上的连续增量、分支与身份隔离

use super::*;

#[tokio::test]
async fn http_history_follows_completed_output_on_its_own_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let tool = json!({"type":"function_call","name":"lookup","call_id":"c","arguments":"{}"});
    let message = json!({"type":"message","role":"assistant","content":"ok"});
    let (frames, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn({
        let tool = tool.clone();
        let message = message.clone();
        async move {
            // 更换会话池键后在另一条连接上从全量重新开始
            for turns in [0..6, 6..9] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut ws = accept_codex_test_websocket(socket).await;
                for turn in turns {
                    let frame = ws.next().await.unwrap().unwrap().into_text().unwrap();
                    frames
                        .send(serde_json::from_str::<Value>(&frame).unwrap())
                        .unwrap();
                    let output = if turn == 0 {
                        for event in ["response.output_item.added", "response.output_item.done"] {
                            let event = json!({"type":event,"item":tool,"output_index":0});
                            ws.send(Message::Text(event.to_string().into()))
                                .await
                                .unwrap();
                        }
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
    for turn in 0..9 {
        let next = json!({"role":"user","content":format!("turn {turn}")});
        match turn {
            0 => {}
            1 => {
                history.push(tool.clone());
                history.push(json!({"type":"function_call_output","call_id":"c","output":"found"}));
            }
            _ => {
                history.push(message.clone());
                history.push(next);
            }
        }
        if turn == 3 {
            history[0]["content"] = json!("edited");
        }
        let instructions = if turn < 4 { "original" } else { "changed" };
        let mut request = codex_request("model", instructions, history.clone());
        request.client_api_key_id = Some(if turn < 5 { "key-a" } else { "key-b" }.into());
        request.local_conversation_id = Some(if turn < 6 { "session" } else { "other" }.into());
        backend
            .create_response(&request, request_context("req", Some("acct")))
            .await
            .unwrap();
        let sent = seen.recv().await.unwrap();
        if matches!(turn, 1 | 2 | 8) {
            assert_eq!(sent["previous_response_id"], format!("resp_{}", turn - 1));
            assert_eq!(sent["input"], json!([history.last().unwrap()]));
        } else {
            assert!(sent.get("previous_response_id").is_none(), "turn {turn}");
            assert_eq!(sent["input"], json!(history));
        }
    }
    server.await.unwrap();
}
