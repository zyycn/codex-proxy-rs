//! 隐私规则在真实 HTTP、WebSocket 和发送前拒绝边界的合同

use super::*;
use crate::transport::privacy::{policy, rule, workspace_rule};
use gateway_core::settings::privacy::{CodexPrivacyPolicy, PrivacyAction, PrivacyScope};
use gateway_protocol::request::{JsonBodyBuffer, StringDigests};

fn privacy_context(policy: &CodexPrivacyPolicy, fallback: bool) -> AttemptContext {
    let context = AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new("req_privacy").unwrap(),
            ClientApiKeyId::new("key_openai_contract").unwrap(),
        )
        .with_privacy(Some(
            provider_openai::transport::privacy::compile(policy).unwrap(),
        )),
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(30),
        account_policy(),
        AccountAttemptContext::new(BTreeSet::new(), None, None)
            .with_account_scope(contract_account_scope()),
        None,
        CancellationToken::new(),
    );
    if fallback {
        context.with_transport(AttemptTransport::Fallback)
    } else {
        context
    }
}

fn outbound_policy(aggregate: bool) -> CodexPrivacyPolicy {
    let mut auth = rule(
        PrivacyScope::RequestHeader,
        "authorization",
        PrivacyAction::SetValue,
    );
    auth.steps[0].value = json!("Bearer configured-synthetic-token");
    let mut input = rule(
        PrivacyScope::RequestBody,
        "$.input[0].content[0].text",
        PrivacyAction::RegexReplace,
    );
    input.id = "input".into();
    input.steps[0].pattern = Some("hello".into());
    input.steps[0].replacement = "hellohello".into();
    let mut metadata = rule(
        PrivacyScope::TurnMetadata,
        "$.workspaces",
        PrivacyAction::RemoveField,
    );
    metadata.id = "metadata".into();
    let mut originator = rule(
        PrivacyScope::RequestBody,
        "$.client_metadata.originator",
        PrivacyAction::RegexReplace,
    );
    originator.id = "originator".into();
    originator.steps[0].pattern = Some(wire_profile().snapshot().originator);
    originator.steps[0].replacement = "privacy-override".into();
    if aggregate {
        auth.steps.extend(input.steps);
        auth.steps.extend(metadata.steps);
        auth.steps.extend(originator.steps);
        policy(vec![auth])
    } else {
        policy(vec![auth, input, metadata, originator])
    }
}

fn metadata_operation() -> Operation {
    let header =
        json!({"workspaces":{"/home/alex/private":{}},"request_kind":"turn","header_only":true});
    let client = json!({"workspaces":{"/home/alex/private":{}},"tool_namespaces_info":{"tools":["example"]}});
    let body = json!({"model":"gpt-5.4","input":"hello","turnMetadata":header.to_string(),
        "client_metadata":{"originator":"codex_exec","x-codex-turn-metadata":client.to_string()}});
    Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", body.as_object().unwrap().clone()).unwrap(),
    ))
}

fn workspace_operation(session: &str, owner: &str) -> Operation {
    let metadata = json!({"session_id":session,"turn_state":"source-turn-state","baggage":"source-baggage","workspaces":{
        "/Users/alex/projects/private":{"associated_remote_urls":{"origin":"https://example.invalid/private"},"latest_git_commit_hash":"abc","has_changes":true}
    }});
    let body = json!({"model":"gpt-5.4","input":"read /Users/alex/projects/private/note.txt",
        "client_metadata":{"x-codex-turn-metadata":metadata.to_string()}});
    let payload = ProtocolPayload::json_object("openai", body.as_object().unwrap().clone())
        .unwrap()
        .with_context(
            json!({"session_id":session,"turn_metadata":metadata.to_string()})
                .as_object()
                .unwrap()
                .clone(),
        );
    let state = ProviderSessionState::new(
        "openai",
        json!({"account_id":owner, "conversation_id":session, "continuation_scope":"persisted"})
            .as_object()
            .unwrap()
            .clone(),
    )
    .unwrap();
    Operation::Generate(
        GenerateRequest::from_protocol_payload(payload).with_provider_session_state(state),
    )
}

fn workspace_policy() -> CodexPrivacyPolicy {
    policy(vec![workspace_rule("user")])
}

fn assert_workspace_alias(header: &str, body: &Value) -> String {
    let header: Value = serde_json::from_str(header).unwrap();
    let client: Value = serde_json::from_str(
        body["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(header["workspaces"], client["workspaces"]);
    let workspaces = header["workspaces"].as_object().unwrap();
    assert_eq!(workspaces.len(), 1);
    let (path, metadata) = workspaces.iter().next().unwrap();
    assert!(path.starts_with("/Users/user/projects/"));
    assert!(!path.contains("private"));
    assert_eq!(*metadata, json!({}));
    assert_eq!(
        body["input"][0]["content"][0]["text"],
        "read /Users/alex/projects/private/note.txt"
    );
    path.clone()
}

#[tokio::test]
async fn privacy_workspace_rotation_and_account_isolation_share_the_selected_account() {
    let stores = [
        Arc::new(MemoryAccountStore::default()),
        Arc::new(MemoryAccountStore::default()),
    ];
    let accounts = ["acct_provider_contract", "acct_scope_new"];
    for (store, account) in stores.iter().zip(accounts) {
        create_account(store, account).await;
    }
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(CAPTURE_COMPLETED_SSE),
        )
        .mount(&server)
        .await;
    let providers = stores.map(|store| provider_with_base_url(&store, server.uri()));
    for (account, session, owner) in [
        (0, "workspace-session-a", 0),
        (0, "workspace-session-a", 0),
        (1, "workspace-session-a", 0),
        (1, "workspace-session-a", 1),
        (1, "workspace-session-b", 1),
        (0, "workspace-session-a", 1),
    ] {
        let mut stream = providers[account]
            .clone()
            .execute(
                planned_request("openai", workspace_operation(session, accounts[owner])),
                privacy_context(&workspace_policy(), true),
            )
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    }
    let requests = server.received_requests().await.unwrap();
    let aliases = requests
        .iter()
        .map(|request| {
            assert_workspace_alias(
                request.headers["x-codex-turn-metadata"].to_str().unwrap(),
                &captured_request_body(request),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(aliases.len(), 6);
    assert_eq!(aliases[0], aliases[1]);
    assert_ne!(aliases[0], aliases[2]);
    assert_eq!(aliases[2], aliases[3]);
    assert_ne!(aliases[3], aliases[4]);
    assert_eq!(aliases[0], aliases[5]);
    for (index, request) in requests.iter().enumerate() {
        let metadata: Value =
            serde_json::from_str(request.headers["x-codex-turn-metadata"].to_str().unwrap())
                .unwrap();
        let switched = matches!(index, 2 | 5);
        for field in ["turn_state", "baggage"] {
            assert_eq!(metadata.get(field).is_none(), switched);
        }
    }
}

#[tokio::test]
async fn privacy_workspace_alias_matches_websocket_opening_and_reused_frames() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let captured = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut metadata = String::new();
        let mut socket =
            crate::transport::accept_codex_test_websocket_with(stream, |request, response| {
                metadata = request.headers()["x-codex-turn-metadata"]
                    .to_str()
                    .unwrap()
                    .to_owned();
                response.headers_mut().insert(
                    "sec-websocket-extensions",
                    "permessage-deflate".parse().unwrap(),
                );
            })
            .await;
        let mut aliases = Vec::new();
        for n in 0..2 {
            let frame = timeout(Duration::from_secs(10), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .into_text()
                .unwrap();
            let body: Value = serde_json::from_str(&frame).unwrap();
            aliases.push(assert_workspace_alias(&metadata, &body));
            let completed = json!({"type":"response.completed","response":{
                "id":format!("resp_workspace_{n}"),"model":"gpt-5.4","status":"completed",
                "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]
            }});
            socket
                .send(Message::Text(completed.to_string().into()))
                .await
                .unwrap();
        }
        assert_eq!(aliases[0], aliases[1]);
    });
    let provider = provider_with_base_url(&store, format!("http://{address}"));
    for _ in 0..2 {
        let mut stream = provider
            .clone()
            .execute(
                planned_request(
                    "openai",
                    workspace_operation("workspace-session", "acct_provider_contract"),
                ),
                privacy_context(&workspace_policy(), false),
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(15), async {
            while let Some(event) = stream.next().await {
                event.unwrap();
            }
        })
        .await
        .unwrap();
    }
    captured.await.unwrap();
}

fn index_upload(request: &mut GenerateRequest) -> Arc<StringDigests> {
    let mut upload = JsonBodyBuffer::default();
    for chunk in serde_json::to_vec(request.protocol_payload().body())
        .unwrap()
        .chunks(4096)
    {
        upload.append(chunk, usize::MAX);
    }
    let index = upload.finish().1.expect("long input");
    request.set_string_digests(&index);
    index
}

#[tokio::test]
async fn switched_account_filters_only_the_first_frame_and_continues_under_workspace_privacy() {
    let store = Arc::new(MemoryAccountStore::default());
    let account = "acct_provider_contract";
    create_account(&store, account).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        provider_with_base_url(&store, format!("http://{}", listener.local_addr().unwrap()));
    let call = json!({"type":"function_call","id":"fc_1","name":"check","arguments":"{}","call_id":"call_1"});
    let output = json!({"type":"function_call_output","call_id":"call_1","output":"ok"});
    let mut input = vec![json!({"type":"message","role":"user","content":"first"})];
    input.extend((0..185).map(|i| json!({"type":"reasoning","id":format!("rs_{i}"),"summary":[],"encrypted_content":"old"})));
    input[1]["encrypted_content"] = json!("x".repeat(64 * 1024));
    let git_index = input.len();
    input.push(json!({"type":"function_call_output","namespace":"agent",
        "name":"codex_git_state","output":correlation::desktop_git_context()}));
    let complete = json!({"type":"response.completed","response":{
        "id":"resp_rotated","model":"gpt-5.4","status":"completed","output":[call]
    }});
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket =
            crate::transport::accept_codex_test_websocket_with(stream, |request, _| {
                assert_scoped_id(
                    request.headers()["session-id"].to_str().unwrap(),
                    "rotation-session",
                );
                assert!(!request.headers().contains_key("x-codex-turn-state"));
            })
            .await;
        let mut frames = vec![];
        for n in 0..3 {
            if n == 2 {
                // 工作区确实变化时必须另建连接，保留旧 socket 排除因断线而重连
                let (stream, _) = listener.accept().await.unwrap();
                socket = accept_codex_test_websocket(stream).await;
            }
            let frame = socket.next().await.unwrap().unwrap();
            frames.push(serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap());
            let event = if n == 0 {
                socket.send(Message::Text(json!({"type":"response.metadata","headers":{"x-codex-turn-state":"new-state"}}).to_string().into())).await.unwrap();
                complete.clone()
            } else {
                json!({"type":"response.completed","response":{
                    "id":format!("resp_rotated_{n}"),"model":"gpt-5.4","status":"completed","output":[]
                }})
            };
            socket
                .send(Message::Text(event.to_string().into()))
                .await
                .unwrap();
        }
        frames
    });
    // 仅隐藏 Git 路径，保留自动上下文中的其他字段以验证换号前缀
    let mut policy = workspace_policy();
    for step in &mut policy.rules[0].steps {
        if step.scope == PrivacyScope::DesktopGitContext {
            step.selector = "$.path".into();
        }
    }
    let session = "rotation-session";
    for (n, owner) in ["acct_previous", account, account].into_iter().enumerate() {
        let path = if n < 2 {
            "/Users/alex/private"
        } else {
            "/Users/alex/other-project"
        };
        let metadata = json!({"session_id":session, "thread_id":session, "window_id":"win", "turn_id":"same-turn",
            "workspaces":{(path):{}}, "future_field":"preserved"}).to_string();
        let body = json!({"model":"gpt-5.4","stream":true,"store":false,"input":input,
            "prompt_cache_key":session,"client_metadata":{"x-codex-turn-metadata":metadata}});
        let context = json!({"session_id":session,"thread_id":session,"turn_metadata":metadata,
            "turn_state":if n == 0 {"old-state"} else {"new-state"}});
        let payload = ProtocolPayload::json_object("openai", body.as_object().unwrap().clone())
            .unwrap()
            .with_context(context.as_object().unwrap().clone());
        let state = ProviderSessionState::new(
            "openai",
            json!({"account_id":owner,"conversation_id":session,"continuation_scope":"persisted"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
        let mut request =
            GenerateRequest::from_protocol_payload(payload).with_provider_session_state(state);
        // 只有换号首包分块接收，下一包走普通解码时也要匹配清理前的推理项
        let _index = (n == 0).then(|| index_upload(&mut request));
        let mut response = provider
            .clone()
            .execute(
                planned_request("openai", Operation::Generate(request)),
                privacy_context(&policy, false),
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(5), async {
            while let Some(event) = response.next().await {
                event.unwrap();
            }
        })
        .await
        .unwrap();
        if n == 0 {
            input.extend([call.clone(), output.clone()]);
        }
    }
    let frames = server.await.unwrap();
    assert_eq!(frames[0]["input"].as_array().unwrap().len(), 2);
    assert_eq!(frames[0]["input"][0], input[0]);
    let git = |item: &Value| correlation::desktop_git_state(item["output"].as_str().unwrap());
    let first_git = git(&frames[0]["input"][1]);
    assert!(first_git["sessionId"].is_string());
    assert!(first_git["threadId"].is_string());
    assert_eq!(first_git["branch"], "main");
    assert!(first_git.get("path").is_none());
    assert_eq!(frames[1]["previous_response_id"], "resp_rotated");
    assert_eq!(frames[1]["input"], json!([output]));
    assert!(frames[2].get("previous_response_id").is_none());
    assert_eq!(frames[2]["input"].as_array().unwrap().len(), input.len());
    let replayed_git = git(&frames[2]["input"][git_index]);
    assert!(replayed_git["sessionId"].is_string());
    assert!(replayed_git["threadId"].is_string());
    assert_eq!(first_git["sessionId"], replayed_git["sessionId"]);
    assert_eq!(first_git["threadId"], replayed_git["threadId"]);
    assert!(replayed_git.get("path").is_none());
    let cache_key = frames[0]["prompt_cache_key"].as_str().unwrap();
    assert!(!cache_key.is_empty());
    for (n, frame) in frames.iter().enumerate() {
        let metadata = &frame["client_metadata"];
        let turn: Value =
            serde_json::from_str(metadata["x-codex-turn-metadata"].as_str().unwrap()).unwrap();
        assert_eq!(turn["future_field"], "preserved");
        assert!(!turn["workspaces"].to_string().contains("private"));
        for key in ["session_id", "thread_id", "window_id"] {
            assert!(turn.get(key).is_some(), "{key}");
        }
        assert_eq!(
            metadata.get("x-codex-turn-state").and_then(Value::as_str),
            (n != 0).then_some("new-state")
        );
        assert_eq!(frame["prompt_cache_key"], cache_key);
    }
}

#[tokio::test]
async fn privacy_history_matching_uses_the_sanitized_request() {
    for rewrite_body in [false, true] {
        let turns = if rewrite_body { 4 } else { 2 };
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, "acct_provider_contract").await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let output = json!({"type":"message","id":"msg_workspace","role":"assistant",
            "status":"completed","content":[{"type":"output_text","text":"ok"}]});
        let server_output = output.clone();
        let captured = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut metadata = String::new();
            let mut socket =
                crate::transport::accept_codex_test_websocket_with(stream, |request, _| {
                    if rewrite_body {
                        assert_eq!(
                            request.headers()["authorization"],
                            "Bearer configured-token"
                        );
                    }
                    metadata = request.headers()["x-codex-turn-metadata"]
                        .to_str()
                        .unwrap()
                        .to_owned();
                })
                .await;
            let mut frames = Vec::new();
            for n in 0..turns {
                let frame = timeout(Duration::from_secs(10), socket.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap()
                    .into_text()
                    .unwrap();
                frames.push(serde_json::from_str::<Value>(&frame).unwrap());
                let mut output = server_output.clone();
                output["id"] = json!(format!("msg_workspace_{n}"));
                let completed = json!({"type":"response.completed","response":{
                    "id":format!("resp_workspace_{n}"),"model":"gpt-5.4",
                    "status":"completed","output":[output]
                }});
                socket
                    .send(Message::Text(completed.to_string().into()))
                    .await
                    .unwrap();
            }
            (metadata, frames)
        });
        let provider = provider_with_base_url(&store, format!("http://{address}"));
        let mut config = workspace_policy();
        if rewrite_body {
            let mut rewrite = rule(
                PrivacyScope::RequestBody,
                "$.input[*].content[*].text",
                PrivacyAction::RegexReplace,
            );
            rewrite.id = "rewrite-input".into();
            rewrite.steps[0].pattern = Some("hello".into());
            rewrite.steps[0].replacement = "hellohello".into();
            config.rules.push(rewrite);
            let mut header = rule(
                PrivacyScope::RequestHeader,
                "authorization",
                PrivacyAction::SetValue,
            );
            header.id = "rewrite-header".into();
            header.steps[0].value = json!("Bearer configured-token");
            config.rules.push(header);
        }
        let padding = "x".repeat(8192);
        let mut history = vec![
            json!({"type":"message","role":"user","content":[{
                "type":"input_text","text":"read /Users/alex/projects/private/note.txt"
            }]}),
            json!({"type":"message","role":"user","content":[{
                "type":"input_text","text":format!("hello{padding}")
            }]}),
            json!({"type":"function_call_output","namespace":"agent","name":"codex_git_state",
                "output":r#"<environment_context><git>{"branch":"private"}</git></environment_context>"#}),
        ];
        let next = json!({"type":"message","role":"user","content":[{
            "type":"input_text","text":"continue hello"
        }]});
        for n in 0..turns {
            if n > 0 {
                let mut previous = output.clone();
                previous["id"] = json!(format!("msg_workspace_{}", n - 1));
                history.extend([previous, next.clone()]);
            }
            if rewrite_body && n == 2 {
                config.rules[1].steps[0].replacement = "greetings".into();
            }
            let Operation::Generate(original) =
                workspace_operation("workspace-history", "acct_provider_contract")
            else {
                unreachable!();
            };
            let mut body = original.protocol_payload().body().clone();
            body.insert("input".into(), json!(history));
            body.insert("stream".into(), json!(true));
            let mut request = GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object("openai", body)
                    .unwrap()
                    .with_context(original.protocol_payload().context().clone()),
            )
            .with_provider_session_state(
                original.provider_session_state("openai").unwrap().clone(),
            );
            // 同一原文经不同规则改写时，上传索引不能使旧前缀继续命中
            let _index = index_upload(&mut request);
            let mut stream = provider
                .clone()
                .execute(
                    planned_request("openai", Operation::Generate(request)),
                    privacy_context(&config, false),
                )
                .await
                .unwrap();
            timeout(Duration::from_secs(15), async {
                while let Some(event) = stream.next().await {
                    event.unwrap();
                }
            })
            .await
            .unwrap();
        }
        let (metadata, frames) = captured.await.unwrap();
        assert_workspace_alias(&metadata, &frames[0]);
        let cleared = "<environment_context><git>{}</git></environment_context>";
        assert_eq!(frames[0]["input"][2]["output"], cleared);
        assert!(
            frames
                .iter()
                .all(|frame| frame["client_metadata"]["x-codex-turn-metadata"]
                    == frames[0]["client_metadata"]["x-codex-turn-metadata"])
        );
        assert!(frames[0].get("previous_response_id").is_none());
        assert_eq!(frames[1]["previous_response_id"], "resp_workspace_0");
        let mut expected_next = next.clone();
        if rewrite_body {
            assert_eq!(
                frames[0]["input"][1]["content"][0]["text"],
                format!("hellohello{padding}")
            );
            expected_next["content"][0]["text"] = json!("continue hellohello");
        }
        assert_eq!(frames[1]["input"], json!([expected_next]));
        if rewrite_body {
            assert!(frames[2].get("previous_response_id").is_none());
            let mut expected_full = history[..7].to_vec();
            expected_full[1]["content"][0]["text"] = json!(format!("greetings{padding}"));
            expected_full[2]["output"] = json!(cleared);
            for index in [4, 6] {
                expected_full[index]["content"][0]["text"] = json!("continue greetings");
            }
            assert_eq!(frames[2]["input"], json!(expected_full));
            assert_eq!(frames[3]["previous_response_id"], "resp_workspace_2");
            expected_next["content"][0]["text"] = json!("continue greetings");
            assert_eq!(frames[3]["input"], json!([expected_next]));
        }
    }
}

fn assert_metadata_filtered(raw: &str, client_copy: bool) {
    let metadata: Value = serde_json::from_str(raw).unwrap();
    assert!(metadata.get("workspaces").is_none());
    if client_copy {
        assert_eq!(
            metadata["tool_namespaces_info"],
            json!({"tools":["example"]})
        );
        assert!(metadata.get("header_only").is_none());
    } else {
        assert_eq!(metadata["header_only"], true);
        assert!(metadata.get("tool_namespaces_info").is_none());
    }
}

#[tokio::test]
async fn privacy_json_endpoints_preserve_untouched_bytes_and_rewrite_matched_body() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"output":"ok"})))
        .mount(&server)
        .await;
    let provider = provider_with_base_url(&store, server.uri());
    let raw = Bytes::from_static(
        br#"{ "id":"search", "workspaces":{"/private":{}}, "future":1, "future":2 }"#,
    );
    for (change_body, cancel_edits) in [(false, false), (false, true), (true, false)] {
        let mut config = outbound_policy(false);
        config.rules.truncate(1);
        if cancel_edits {
            for value in [3, 2] {
                let mut set = rule(
                    PrivacyScope::RequestBody,
                    "$.future",
                    PrivacyAction::SetValue,
                );
                set.steps[0].value = json!(value);
                config.rules[0].steps.extend(set.steps);
            }
        }
        if change_body {
            let mut remove = rule(
                PrivacyScope::RequestBody,
                "$.workspaces",
                PrivacyAction::RemoveField,
            );
            remove.id = "remove-workspace".into();
            config.rules.push(remove);
        }
        let operation = Operation::Search(StandaloneSearchRequest::from_raw_json(
            RawJsonPayload::new("openai", raw.clone()).unwrap(),
        ));
        let mut stream = provider
            .clone()
            .execute(
                planned_provider_endpoint_request("openai", operation),
                privacy_context(&config, false),
            )
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        let sent = requests.last().unwrap();
        assert_eq!(
            sent.headers["authorization"],
            "Bearer configured-synthetic-token"
        );
        if change_body {
            let mut value: Value = serde_json::from_slice(&sent.body).unwrap();
            assert_scoped_id(value["id"].as_str().unwrap(), "search");
            value.as_object_mut().unwrap().remove("id");
            assert_eq!(value, json!({"future":2}));
        } else {
            assert_scoped_search_body(&sent.body, &raw);
        }
    }
}

#[tokio::test]
async fn privacy_rewrites_final_http_headers_and_body_once_per_attempt() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(CAPTURE_COMPLETED_SSE),
        )
        .mount(&server)
        .await;
    let provider = provider_with_base_url(&store, server.uri());
    let operation = metadata_operation();
    for aggregate in [false, true] {
        let mut stream = provider
            .clone()
            .execute(
                planned_request("openai", operation.clone()),
                privacy_context(&outbound_policy(aggregate), true),
            )
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let body = captured_request_body(&request);
        assert_metadata_filtered(
            request.headers["x-codex-turn-metadata"].to_str().unwrap(),
            false,
        );
        assert_metadata_filtered(
            body["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
            true,
        );
        assert_eq!(
            request.headers["authorization"],
            "Bearer configured-synthetic-token"
        );
        assert_eq!(body["input"][0]["content"][0]["text"], "hellohello");
        assert_eq!(body["client_metadata"]["originator"], "privacy-override");
    }
}

#[tokio::test]
async fn privacy_rejection_is_not_sent_and_cannot_retry_or_rotate() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    let mut invalid_target = rule(
        PrivacyScope::RequestBody,
        "$.input[0].content[0].text",
        PrivacyAction::SetValue,
    );
    invalid_target.steps[0].value = json!(42);
    let provider = provider_with_base_url(&store, server.uri());
    let result = provider
        .execute(
            planned_request("openai", generate_operation()),
            privacy_context(&policy(vec![invalid_target]), true),
        )
        .await;
    let error = match result {
        Err(error) => error,
        Ok(mut stream) => stream.next().await.unwrap().err().unwrap(),
    };
    assert_eq!(error.kind(), ProviderErrorKind::InvalidRequest);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    assert!(error.retry_is_prohibited());
    let visible = error.client_visible_upstream_error().unwrap();
    assert_eq!(visible.code(), Some("privacy_policy_rejected"));
    assert_eq!(visible.error_type(), Some("invalid_request_error"));
    assert_eq!(
        visible.message(),
        "A gateway privacy rule could not process this request."
    );
    assert!(!visible.message().contains("$.input"));
    assert_eq!(
        error.diagnostic().unwrap().code(),
        Some("privacy_policy_rejected")
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn privacy_rewrites_websocket_handshake_and_frame_once() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let captured = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket =
            crate::transport::accept_codex_test_websocket_with(stream, |request, response| {
                assert_eq!(
                    request.headers()["authorization"],
                    "Bearer configured-synthetic-token"
                );
                assert_metadata_filtered(
                    request.headers()["x-codex-turn-metadata"].to_str().unwrap(),
                    false,
                );
                response.headers_mut().insert(
                    "sec-websocket-extensions",
                    "permessage-deflate".parse().unwrap(),
                );
            })
            .await;
        let frame = socket.next().await.unwrap().unwrap().into_text().unwrap();
        let body: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(body["client_metadata"]["originator"], "privacy-override");
        assert_metadata_filtered(
            body["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
            true,
        );
        assert_eq!(body["input"][0]["content"][0]["text"], "hellohello");
        socket.send(Message::Text(json!({"type":"response.completed","response":{"id":"resp_privacy","model":"gpt-5.4","status":"completed","output":[],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}).to_string().into())).await.unwrap();
    });
    let provider = provider_with_base_url(&store, format!("http://{address}"));
    let mut stream = provider
        .execute(
            planned_request("openai", metadata_operation()),
            privacy_context(&outbound_policy(true), false),
        )
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    captured.await.unwrap();
}

#[tokio::test]
async fn privacy_header_change_isolates_websocket_then_reuses_stable_headers() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let captured = tokio::spawn(async move {
        let mut sockets = Vec::new();
        let mut cache_keys = Vec::new();
        let mut session_headers = Vec::new();
        for (expected, trace, requests) in [
            ("Bearer first-synthetic-token", "first-trace", 1),
            ("Bearer second-synthetic-token", "second-trace", 2),
        ] {
            let (stream, _) = timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut socket =
                crate::transport::accept_codex_test_websocket_with(stream, |request, response| {
                    assert_eq!(request.headers()["authorization"], expected);
                    assert_eq!(request.headers()["sentry-trace"], trace);
                    assert_eq!(
                        request.headers()["baggage"],
                        format!("sentry-trace_id={trace}")
                    );
                    session_headers.push(request.headers()["session-id"].clone());
                    response.headers_mut().insert(
                        "sec-websocket-extensions",
                        "permessage-deflate".parse().unwrap(),
                    );
                })
                .await;
            for _ in 0..requests {
                let frame = timeout(Duration::from_secs(5), socket.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap()
                    .into_text()
                    .unwrap();
                let body: Value = serde_json::from_str(&frame).unwrap();
                assert_eq!(body["input"][0]["content"][0]["text"], "hellohello");
                cache_keys.push(body["prompt_cache_key"].as_str().unwrap().to_owned());
                let completed = json!({"type":"response.completed","response":{
                    "id":format!("resp_privacy_pool_{}", cache_keys.len()),"model":"gpt-5.4","status":"completed",
                    "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]
                }});
                socket
                    .send(Message::Text(completed.to_string().into()))
                    .await
                    .unwrap();
            }
            // 保留第一条连接，确保下一次握手是池隔离的结果而非断线重连
            sockets.push(socket);
        }
        assert_eq!(session_headers[0], session_headers[1]);
        assert_eq!(cache_keys.len(), 3);
        assert!(cache_keys.iter().all(|key| key == &cache_keys[0]));
        sockets
    });
    let provider = provider_with_base_url(&store, format!("http://{address}"));
    for (token, trace) in [
        ("Bearer first-synthetic-token", Some("first-trace")),
        ("Bearer second-synthetic-token", Some("second-trace")),
        ("Bearer second-synthetic-token", None),
    ] {
        let mut config = outbound_policy(true);
        config.rules[0].steps[0].value = json!(token);
        let original = generate_with_session_context("privacy-pool", Some("privacy-thread"), None);
        let mut body = original.protocol_payload().body().clone();
        body.insert("prompt_cache_key".into(), json!("privacy-pool-cache"));
        let mut context = original.protocol_payload().context().clone();
        if let Some(trace) = trace {
            context.insert(
                "opaque_request_headers".into(),
                json!([
                    ["sentry-trace", STANDARD.encode(trace)],
                    [
                        "baggage",
                        STANDARD.encode(format!("sentry-trace_id={trace}"))
                    ]
                ]),
            );
        }
        let operation = Operation::Generate(
            GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object("openai", body)
                    .unwrap()
                    .with_context(context),
            )
            .with_provider_session_state(
                ProviderSessionState::new(
                    "openai",
                    json!({
                        "account_id":"acct_provider_contract",
                        "conversation_id":"privacy-pool",
                        "continuation_scope":"persisted"
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                )
                .unwrap(),
            ),
        );
        let mut stream = provider
            .clone()
            .execute(
                planned_request("openai", operation),
                privacy_context(&config, false),
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(5), async {
            while let Some(event) = stream.next().await {
                event.unwrap();
            }
        })
        .await
        .unwrap();
    }
    captured.await.unwrap();
}

#[tokio::test]
async fn privacy_large_images_are_sanitized_once_on_websocket_size_fallback() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut opening = String::new();
        let mut websocket =
            crate::transport::accept_codex_test_websocket_with(socket, |request, response| {
                opening = request.headers()["x-codex-turn-metadata"]
                    .to_str()
                    .unwrap()
                    .to_owned();
                response.headers_mut().insert(
                    "x-codex-websocket-max-message-bytes",
                    "16777216".parse().unwrap(),
                );
            })
            .await;
        while let Some(Ok(message)) = websocket.next().await {
            assert!(!message.is_text());
        }
        let (mut http, _) = listener.accept().await.unwrap();
        let request = crate::transport::read_http_request_with_body(&mut http).await;
        let separator = request
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap();
        let headers = std::str::from_utf8(&request[..separator]).unwrap();
        let metadata = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("x-codex-turn-metadata"))
            .unwrap()
            .1
            .trim();
        let bytes = zstd::stream::decode_all(&request[separator + 4..]).unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            assert_workspace_alias(&opening, &body),
            assert_workspace_alias(metadata, &body)
        );
        assert_eq!(body["input"][0]["extra"], "hellohello");
        assert!(body["input"][0].get("private").is_none());
        assert_eq!(
            body["input"][1]["output"],
            "<environment_context><git>{}</git></environment_context>"
        );
        assert_eq!(body["input"][0]["content"].as_array().unwrap().len(), 5);
        for i in 1..=4 {
            let image = body["input"][0]["content"][i]["image_url"]
                .as_str()
                .unwrap();
            assert_eq!(
                image.strip_prefix("data:image/png;base64,").unwrap().len(),
                9 * 1024 * 1024
            );
        }
        crate::transport::write_completed_sse_response(&mut http).await;
    });
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let provider = provider_with_base_url(&store, base_url);
    let session = "privacy-large";
    let Operation::Generate(template) = workspace_operation(session, "acct_provider_contract")
    else {
        unreachable!()
    };
    let mut body = template.protocol_payload().body().clone();
    let mut parts =
        vec![json!({"type":"input_text","text":"read /Users/alex/projects/private/note.txt"})];
    for _ in 0..4 {
        parts.push(json!({"type":"input_image","image_url":format!("data:image/png;base64,{}","A".repeat(9*1024*1024))}));
    }
    let mut input = json!([{"role":"user","extra":"hello","private":"secret"},
        {"type":"function_call_output","namespace":"agent","name":"codex_git_state",
        "output":r#"<environment_context><git>{"branch":"private","sessionId":"original"}</git></environment_context>"#}]);
    input[0]["content"] = Value::Array(parts);
    body.insert("input".into(), input);
    body.insert("stream".into(), json!(true));
    body.insert("store".into(), json!(false));
    let payload = ProtocolPayload::json_object("openai", body)
        .unwrap()
        .with_context(template.protocol_payload().context().clone());
    let request = GenerateRequest::from_protocol_payload(payload).with_provider_session_state(
        ProviderSessionState::new("openai",json!({"account_id":"acct_provider_contract","conversation_id":session,"continuation_scope":"persisted"}).as_object().unwrap().clone()).unwrap());
    let mut config = workspace_policy();
    let mut edit = rule(
        PrivacyScope::RequestBody,
        "$.input[*].extra",
        PrivacyAction::RegexReplace,
    );
    edit.steps[0].pattern = Some("hello".into());
    edit.steps[0].replacement = "hellohello".into();
    config.rules[0].steps.extend(edit.steps);
    config.rules[0].steps.extend(
        rule(
            PrivacyScope::RequestBody,
            "$.input[*].private",
            PrivacyAction::RemoveField,
        )
        .steps,
    );
    let mut response = provider
        .execute(
            planned_request("openai", Operation::Generate(request)),
            privacy_context(&config, false),
        )
        .await
        .unwrap();
    while let Some(event) = response.next().await {
        event.unwrap();
    }
    server.await.unwrap();
}

#[tokio::test]
async fn transcription_applies_header_privacy_without_decoding_audio_as_json() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/transcribe"))
        .and(header("authorization", "Bearer configured-synthetic-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text":"ok"})))
        .expect(1)
        .mount(&server)
        .await;
    let mut stream = provider_with_base_url(&store, server.uri())
        .execute(
            super::transcription::transcription(),
            privacy_context(&outbound_policy(false), false),
        )
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    super::transcription::assert_upload(&server.received_requests().await.unwrap()[0]);
}
