//! Client Key 与账号会话域的稳定性、HTTP/WS 一致性与工具端点归属回归

use super::*;
use gateway_core::settings::{OpenAiCorrelationScope, OpenAiRequestSettings};

const SESSION_ID: &str = "019b1234-5678-7abc-8def-0123456789ab";
const THREAD_ID: &str = "019b1234-5679-7def-8abc-0123456789ab";
const CONTEXT_WINDOW_ID: &str = "019b1234-567a-7abc-8def-0123456789ab";

fn metadata(window_number: u64) -> Value {
    json!({"session_id":SESSION_ID, "thread_id":THREAD_ID, "turn_id":"source-turn",
        "parent_thread_id":SESSION_ID, "forked_from_thread_id":SESSION_ID,
        "guardian_classifier_source_thread_id":SESSION_ID,
        "prediction_source_thread_id":SESSION_ID, "prediction_source_turn_id":"source-turn",
        "parent_turn_id":"source-turn", "root_turn_id":"source-turn",
        "window_id":format!("{THREAD_ID}:{window_number}"), "window_number":window_number,
        "context_window_id":CONTEXT_WINDOW_ID, "future":{"keep":true},
        "sentry-trace":"source-trace", "baggage":"sentry-environment=synthetic"})
}

pub(super) fn desktop_git_context() -> String {
    let git = json!({
        "sessionId":SESSION_ID, "threadId":THREAD_ID, "clientUserMessageId":"source-turn",
        "appVersion":"previous", "appServerVersion":"previous", "path":"/workspace/project",
        "branch":"main", "headCommitSha":"a".repeat(40), "detached":false
    });
    format!(
        r#"<environment_context><git source="app" trust="untrusted">{git}</git></environment_context>"#
    )
}

pub(super) fn desktop_git_state(context: &str) -> Value {
    let document = roxmltree::Document::parse(context).unwrap();
    let git = document
        .descendants()
        .find(|node| node.has_tag_name("git"))
        .unwrap();
    serde_json::from_str(git.text().unwrap()).unwrap()
}

fn payload(websocket: bool, window_number: u64) -> ProtocolPayload {
    let mut full = metadata(window_number);
    full["tool_namespaces_info"] = json!({"inventory":"body-only"});
    let mut input = account_isolation::isolation_history()
        .as_array()
        .unwrap()
        .clone();
    for (index, item) in input.iter_mut().enumerate() {
        let metadata = item
            .as_object_mut()
            .unwrap()
            .entry("internal_chat_message_metadata_passthrough")
            .or_insert_with(|| json!({}));
        metadata["turn_id"] = json!(if index == 3 {
            "source-turn"
        } else {
            "source-previous-turn"
        });
    }
    let context = desktop_git_context();
    input.insert(
        0,
        json!({"role":"user", "content":[{"type":"input_text",
            "text":format!("<external_codex_git_state>{context}</external_codex_git_state>")
        }], "internal_chat_message_metadata_passthrough":{
            "turn_id":"source-turn", "content_item_kinds":["additional_content.codex_git_state"]
        }}),
    );
    input.insert(
        1,
        json!({"type":"function_call_output","namespace":"agent",
        "name":"codex_git_state","output":context}),
    );
    ProtocolPayload::json_object("openai", json!({
        "model":"gpt-5.4", "input":input,
        "prompt_cache_key":SESSION_ID, "client_metadata":{
            "originator":"codex_exec",
            "session_id":SESSION_ID, "thread_id":THREAD_ID, "turn_id":"source-turn",
            "x-client-turn-id":"source-turn",
            "x-codex-window-id":format!("{THREAD_ID}:{window_number}"), "x-codex-parent-thread-id":SESSION_ID,
            "x-codex-turn-metadata":full.to_string(),
            "ws_request_header_traceparent":"00-11111111111111111111111111111111-2222222222222222-01",
            "ws_request_header_tracestate":"vendor=source",
            "ws_request_header_sentry-trace":"source-trace",
            "ws_request_header_baggage":"sentry-environment=synthetic"
        }
    }).as_object().unwrap().clone()).unwrap().with_context(Map::from_iter([
        ("use_websocket".into(), json!(websocket)),
        ("session_id".into(), json!(SESSION_ID)),
        ("thread_id".into(), json!(THREAD_ID)),
        ("turn_metadata".into(), json!(metadata(window_number).to_string())),
        ("codex_window_id".into(), json!(format!("{THREAD_ID}:{window_number}"))),
        ("opaque_request_headers".into(), json!([
            ["x-client-turn-id",STANDARD.encode("source-turn")],
            ["user-agent", STANDARD.encode("my-client/4.5")],
            ["originator", STANDARD.encode("my-origin")],
            ["traceparent",STANDARD.encode("00-11111111111111111111111111111111-2222222222222222-01")],
            ["tracestate",STANDARD.encode("vendor=source")],
            ["Sentry-Trace",STANDARD.encode("source-trace")],
            ["baggage",STANDARD.encode("sentry-environment=synthetic")],
            ["baggage",STANDARD.encode("sentry-release=synthetic")]
        ])),
    ]))
}

#[tokio::test]
async fn responses_sync_only_existing_string_originators_including_websocket_warmup() {
    let originator = wire_profile().snapshot().originator;
    for api_key in [false, true] {
        for (websocket, warmup) in [(false, false), (true, false), (true, true)] {
            let mut body = json!({"model":"gpt-5.4", "input":[], "client_metadata":{
                "originator":"codex_exec", "extension":{"originator":"nested"}
            }});
            if warmup {
                body["generate"] = json!(false);
            }
            let sent = capture_downstream_request(body, api_key, websocket, false).await;
            assert_eq!(sent["client_metadata"]["originator"], originator);
            assert_eq!(sent["client_metadata"]["extension"]["originator"], "nested");
        }
    }
    for metadata in [
        json!({}),
        json!({"originator":null}),
        json!({"originator":42}),
    ] {
        let body = json!({"model":"gpt-5.4", "input":[], "client_metadata":metadata});
        let sent = capture_downstream_request(body, false, true, false).await;
        assert_eq!(
            sent["client_metadata"].get("originator"),
            metadata.get("originator")
        );
    }
}

#[test]
fn replay_turn_matches_across_transports_only_within_the_same_client_key() {
    let provider = provider_with_base_url(
        &Arc::new(MemoryAccountStore::default()),
        "http://127.0.0.1:1".to_owned(),
    );
    let turn = |ws, client| {
        let op = Operation::Generate(GenerateRequest::from_protocol_payload(payload(ws, 0)));
        provider
            .request_observation(&op, &ClientApiKeyId::new(client).unwrap())
            .continuation
            .turn_hash
            .unwrap()
    };
    let source = turn(true, "key_a");
    assert_eq!(source, turn(false, "key_a"));
    assert_ne!(source, turn(true, "key_b"));
    assert!(!source.contains("source-turn"));
}

#[tokio::test]
async fn correlation_follows_the_configured_scope_across_accounts_and_transports() {
    for scope in [
        OpenAiCorrelationScope::ClientAccount,
        OpenAiCorrelationScope::ClientKey,
    ] {
        assert_correlation_scope(scope).await;
    }
}

async fn assert_correlation_scope(scope: OpenAiCorrelationScope) {
    let stores = [
        Arc::new(MemoryAccountStore::default()),
        Arc::new(MemoryAccountStore::default()),
    ];
    create_account(&stores[0], "acct_scope_same").await;
    create_account(&stores[1], "acct_scope_new").await;
    let mut captures = BTreeMap::new();
    let mut installations = BTreeMap::new();
    for (account, key, passthrough) in [
        (0, "key_a", false),
        (0, "key_a", true),
        (1, "key_a", false),
        (0, "key_b", false),
        (0, "key_a", false),
    ] {
        for (window_number, websocket) in [(0, false), (0, true), (1, false), (1, true)] {
            let (base_url, capture): (
                String,
                BoxFuture<'static, (reqwest::header::HeaderMap, Value)>,
            ) = if websocket {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("http://{}", listener.local_addr().unwrap());
                let task = tokio::spawn(async move {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut headers = None;
                    let mut socket =
                        crate::transport::accept_codex_test_websocket_with(socket, |request, _| {
                            headers = Some(request.headers().clone());
                        })
                        .await;
                    let frame = socket.next().await.unwrap().unwrap();
                    let body = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    socket.send(Message::Text(json!({"type":"response.completed", "response":{
                        "id":"resp_scoped", "model":"gpt-5.4", "status":"completed", "output":[]
                    }}).to_string().into())).await.unwrap();
                    (headers.unwrap(), body)
                });
                (url, Box::pin(async { task.await.unwrap() }))
            } else {
                let server = MockServer::start().await;
                Mock::given(method("POST"))
                    .and(path("/codex/responses"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .insert_header("content-type", "text/event-stream")
                            .set_body_string(CAPTURE_COMPLETED_SSE),
                    )
                    .expect(1)
                    .mount(&server)
                    .await;
                (
                    server.uri(),
                    Box::pin(async move {
                        let requests = server.received_requests().await.unwrap();
                        (
                            requests[0].headers.clone(),
                            captured_request_body(&requests[0]),
                        )
                    }),
                )
            };
            let provider = provider_with_base_url(&stores[account], base_url);
            let profile = passthrough.then(|| {
                provider
                    .resolve_request_profile(&OpaqueProviderData::new(
                        json!({"mode":"passthrough"}).as_object().unwrap().clone(),
                    ))
                    .unwrap()
            });
            let mut stream = provider
                .execute(
                    planned_request(
                        "openai",
                        Operation::Generate(GenerateRequest::from_protocol_payload(payload(
                            websocket,
                            window_number,
                        ))),
                    ),
                    context_for_request(
                        RequestAttemptContext::new(
                            ModelRequestId::new("req_correlation").unwrap(),
                            ClientApiKeyId::new(key).unwrap(),
                        )
                        .with_openai_request_settings(OpenAiRequestSettings {
                            correlation_scope: scope,
                            ..Default::default()
                        })
                        .with_request_profile(profile)
                        .with_request_location(Some(global_request_location())),
                        CancellationToken::new(),
                    ),
                )
                .await
                .unwrap();
            while let Some(event) = stream.next().await {
                event.unwrap();
            }
            let (headers, body) = capture.await;
            let account_id = ["acct_scope_same", "acct_scope_new"][account];
            assert_eq!(headers["authorization"], format!("Bearer at-{account_id}"));
            assert_eq!(
                headers["chatgpt-account-id"],
                format!("chatgpt-{account_id}")
            );
            if passthrough {
                assert_eq!(headers["user-agent"], "my-client/4.5");
                assert_eq!(headers["originator"], "my-origin");
                assert_eq!(body["client_metadata"]["originator"], "codex_exec");
                assert!(!headers.contains_key("version"));
            } else {
                assert_ne!(headers["user-agent"], "my-client/4.5");
                assert_ne!(headers["originator"], "my-origin");
                assert_eq!(
                    body["client_metadata"]["originator"],
                    headers["originator"].to_str().unwrap()
                );
                assert!(headers.contains_key("version"));
            }
            let installation = &headers["x-codex-installation-id"];
            let expected = installations
                .entry(account)
                .or_insert_with(|| installation.clone());
            assert_eq!(installation, expected);
            assert_eq!(
                headers["traceparent"],
                "00-11111111111111111111111111111111-2222222222222222-01"
            );
            assert_eq!(headers["tracestate"], "vendor=source");
            assert_eq!(headers["sentry-trace"], "source-trace");
            assert_eq!(
                headers
                    .get_all("baggage")
                    .iter()
                    .map(|value| value.to_str().unwrap())
                    .collect::<Vec<_>>(),
                ["sentry-environment=synthetic", "sentry-release=synthetic"]
            );
            let flat = &body["client_metadata"];
            assert_eq!(
                flat["ws_request_header_traceparent"],
                headers["traceparent"].to_str().unwrap()
            );
            assert_eq!(flat["ws_request_header_tracestate"], "vendor=source");
            assert_eq!(flat["ws_request_header_sentry-trace"], "source-trace");
            assert_eq!(
                flat["ws_request_header_baggage"],
                "sentry-environment=synthetic"
            );
            assert_eq!(
                headers["x-codex-installation-id"],
                flat["x-codex-installation-id"].as_str().unwrap()
            );
            let header: Value =
                serde_json::from_str(headers["x-codex-turn-metadata"].to_str().unwrap()).unwrap();
            let full: Value =
                serde_json::from_str(flat["x-codex-turn-metadata"].as_str().unwrap()).unwrap();
            for (field, original) in [("session_id", SESSION_ID), ("thread_id", THREAD_ID)] {
                let mapped = flat[field].as_str().unwrap();
                assert_scoped_id(mapped, original);
                let mapped_uuid = uuid::Uuid::parse_str(mapped).unwrap();
                let original_uuid = uuid::Uuid::parse_str(original).unwrap();
                assert_eq!(mapped_uuid.get_version(), Some(uuid::Version::SortRand));
                assert_eq!(mapped_uuid.get_timestamp(), original_uuid.get_timestamp());
                assert_eq!(flat[field], header[field]);
                assert_eq!(flat[field], full[field]);
            }
            assert_eq!(headers["session-id"].to_str().unwrap(), flat["session_id"]);
            assert_eq!(headers["thread-id"].to_str().unwrap(), flat["thread_id"]);
            assert_eq!(headers["x-client-turn-id"], "source-turn");
            assert_eq!(flat["x-client-turn-id"], "source-turn");
            assert_eq!(flat["turn_id"], "source-turn");
            for metadata in [&header, &full] {
                assert_eq!(metadata["sentry-trace"], "source-trace");
                assert_eq!(metadata["baggage"], "sentry-environment=synthetic");
                assert_eq!(metadata["turn_id"], "source-turn");
                assert_eq!(metadata["parent_turn_id"], "source-turn");
                assert_eq!(metadata["root_turn_id"], "source-turn");
                assert_eq!(metadata["prediction_source_thread_id"], flat["session_id"]);
                assert_eq!(metadata["prediction_source_turn_id"], "source-turn");
            }
            assert_eq!(full["parent_thread_id"], flat["session_id"]);
            assert_eq!(full["forked_from_thread_id"], flat["session_id"]);
            assert_eq!(
                full["guardian_classifier_source_thread_id"],
                flat["session_id"]
            );
            let mapped_thread = flat["thread_id"].as_str().unwrap();
            let expected_window = format!("{mapped_thread}:{window_number}");
            assert_eq!(headers["x-codex-window-id"], expected_window);
            assert_eq!(flat["x-codex-window-id"], expected_window);
            assert_eq!(
                headers["x-client-request-id"].to_str().unwrap(),
                mapped_thread
            );
            for metadata in [&header, &full] {
                assert_eq!(metadata["window_id"], expected_window);
                assert_eq!(metadata["window_number"], window_number);
                assert_scoped_id(
                    metadata["context_window_id"].as_str().unwrap(),
                    CONTEXT_WINDOW_ID,
                );
                let window =
                    uuid::Uuid::parse_str(metadata["context_window_id"].as_str().unwrap()).unwrap();
                assert_eq!(window.get_version(), Some(uuid::Version::SortRand));
                assert_eq!(
                    window.get_timestamp(),
                    uuid::Uuid::parse_str(CONTEXT_WINDOW_ID)
                        .unwrap()
                        .get_timestamp()
                );
                assert_ne!(metadata["context_window_id"], metadata["window_id"]);
            }
            assert!(header.get("tool_namespaces_info").is_none());
            assert_eq!(full["tool_namespaces_info"]["inventory"], "body-only");
            assert_eq!(full["future"], metadata(window_number)["future"]);
            let input = body["input"].as_array().unwrap();
            assert_eq!(
                input[0]["internal_chat_message_metadata_passthrough"],
                json!({"turn_id":flat["turn_id"], "content_item_kinds":["additional_content.codex_git_state"]}),
            );
            let previous_turn = &input[2]["internal_chat_message_metadata_passthrough"]["turn_id"];
            assert_eq!(previous_turn, "source-previous-turn");
            assert_ne!(previous_turn, &flat["turn_id"]);
            let mut expected_history = account_isolation::isolation_history();
            for (index, item) in expected_history
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .enumerate()
            {
                let metadata = item
                    .as_object_mut()
                    .unwrap()
                    .entry("internal_chat_message_metadata_passthrough")
                    .or_insert_with(|| json!({}));
                metadata["turn_id"] = json!(if index == 3 {
                    "source-turn"
                } else {
                    "source-previous-turn"
                });
            }
            assert_eq!(json!(&input[2..]), expected_history);
            let context = input[1]["output"].as_str().unwrap();
            assert_eq!(
                input[0]["content"][0]["text"],
                format!("<external_codex_git_state>{context}</external_codex_git_state>")
            );
            let git = desktop_git_state(context);
            for (desktop, wire) in [
                ("sessionId", "session_id"),
                ("threadId", "thread_id"),
                ("clientUserMessageId", "turn_id"),
            ] {
                assert_eq!(git[desktop], flat[wire]);
            }
            assert_eq!(git["path"], "/workspace/project");
            if passthrough {
                assert_eq!(git["appServerVersion"], "previous");
                assert_eq!(git["appVersion"], "previous");
            } else {
                assert_eq!(
                    git["appServerVersion"],
                    wire_profile().snapshot().codex_version
                );
                assert_eq!(git["appVersion"], wire_profile().snapshot().desktop_version);
            }
            assert_eq!(git["branch"], "main");
            assert_eq!(git["headCommitSha"], "a".repeat(40));
            assert_eq!(git["detached"], false);
            assert_scoped_id(body["prompt_cache_key"].as_str().unwrap(), SESSION_ID);
            assert_eq!(body["prompt_cache_key"], flat["session_id"]);
            let ids = [flat["session_id"].clone(), flat["thread_id"].clone()];
            let expected = captures
                .entry((account, key))
                .or_insert_with(|| ids.clone());
            assert_eq!(&ids, expected);
        }
    }
    assert_ne!(installations[&0], installations[&1]);
    let original = &captures[&(0, "key_a")];
    let switched = &captures[&(1, "key_a")];
    let other_key = &captures[&(0, "key_b")];
    for (index, id) in original.iter().enumerate() {
        assert_ne!(id, &other_key[index]);
        match scope {
            OpenAiCorrelationScope::ClientAccount => assert_ne!(id, &switched[index]),
            OpenAiCorrelationScope::ClientKey => assert_eq!(id, &switched[index]),
        }
    }
}

#[tokio::test]
async fn account_switch_maps_session_fields_consistently_from_the_first_request() {
    let payload = payload(false, 1);
    let mut context = payload.context().clone();
    context.insert("client_request_id".into(), json!(SESSION_ID));
    context["opaque_request_headers"]
        .as_array_mut()
        .unwrap()
        .push(json!(["x-client-request-id", STANDARD.encode(SESSION_ID)]));
    let request = capture_scoped_http_request(
        "req_switch_metadata",
        "acct_scope_new",
        "acct_scope_same",
        payload.body().clone(),
        context,
    )
    .await;
    let body = captured_request_body(&request);
    assert_eq!(
        request.headers["x-client-request-id"],
        body["prompt_cache_key"].as_str().unwrap()
    );
    assert_eq!(
        request.headers["session-id"],
        body["prompt_cache_key"].as_str().unwrap()
    );
    for encoded in [
        request.headers["x-codex-turn-metadata"].to_str().unwrap(),
        body["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .unwrap(),
    ] {
        let turn: Value = serde_json::from_str(encoded).unwrap();
        assert_eq!(turn["session_id"], body["prompt_cache_key"]);
        assert_eq!(
            turn["thread_id"],
            request.headers["thread-id"].to_str().unwrap()
        );
        assert_eq!(
            turn["window_id"],
            format!("{}:1", turn["thread_id"].as_str().unwrap())
        );
        assert_scoped_id(
            turn["context_window_id"].as_str().unwrap(),
            CONTEXT_WINDOW_ID,
        );
        assert_eq!(turn["turn_id"], "source-turn");
        assert_eq!(turn["future"], json!({"keep":true}));
    }
    for context in [
        &body["input"][0]["content"][0]["text"],
        &body["input"][1]["output"],
    ] {
        let git = desktop_git_state(context.as_str().unwrap());
        assert_eq!(git["sessionId"], body["prompt_cache_key"]);
        assert_eq!(
            git["threadId"],
            request.headers["thread-id"].to_str().unwrap()
        );
        assert_eq!(git["clientUserMessageId"], "source-turn");
        assert_eq!(git["path"], "/workspace/project");
    }
}

#[tokio::test]
async fn window_aliases_preserve_structure_without_reinterpreting_opaque_ids() {
    for (original, number) in [
        (format!("{THREAD_ID}:0"), Some(0)),
        (format!("{THREAD_ID}:1"), Some(1)),
        ("custom-window".to_owned(), None),
        (format!("{THREAD_ID}:next"), None),
    ] {
        let metadata = json!({
            "thread_id": THREAD_ID,
            "window_id": original,
            "codexWindowId": original,
            "x-codex-window-id": original,
            "context_window_id": original,
        });
        let request = capture_scoped_http_request(
            "req_window_aliases",
            "acct_scope_same",
            "acct_scope_same",
            json!({
                "model":"gpt-5.4", "input":[],
                "turnMetadata": metadata,
                "turn_metadata": metadata.to_string(),
                "client_metadata": metadata,
            })
            .as_object()
            .unwrap()
            .clone(),
            Map::new(),
        )
        .await;
        let body = captured_request_body(&request);
        let encoded: Value = serde_json::from_str(body["turn_metadata"].as_str().unwrap()).unwrap();
        for mapped in [&body["turnMetadata"], &encoded, &body["client_metadata"]] {
            let window = mapped["window_id"].as_str().unwrap();
            assert_eq!(mapped["codexWindowId"], window);
            assert_eq!(mapped["x-codex-window-id"], window);
            if let Some(number) = number {
                assert_eq!(
                    window,
                    format!("{}:{number}", mapped["thread_id"].as_str().unwrap())
                );
                assert_ne!(mapped["context_window_id"], window);
            } else {
                assert_scoped_id(window, &original);
                assert_eq!(mapped["context_window_id"], window);
            }
            assert_scoped_id(mapped["context_window_id"].as_str().unwrap(), &original);
        }
    }
}

#[tokio::test]
async fn search_and_images_use_the_responses_session_and_preserve_turn_identity() {
    for scope in [
        OpenAiCorrelationScope::ClientAccount,
        OpenAiCorrelationScope::ClientKey,
    ] {
        assert_endpoint_session(scope).await;
    }
}

async fn assert_endpoint_session(scope: OpenAiCorrelationScope) {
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
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/codex/alpha/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"output":"result"})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":[]})))
        .expect(2)
        .mount(&server)
        .await;
    let provider = provider_with_base_url(&store, server.uri());
    let attempt = |id| {
        context_for_request(
            RequestAttemptContext::new(
                ModelRequestId::new(id).unwrap(),
                ClientApiKeyId::new("key_openai_contract").unwrap(),
            )
            .with_openai_request_settings(OpenAiRequestSettings {
                correlation_scope: scope,
                ..Default::default()
            }),
            CancellationToken::new(),
        )
    };
    let generate = Operation::Generate(GenerateRequest::from_protocol_payload(payload(false, 0)));
    let search = Operation::Search(StandaloneSearchRequest::from_raw_json(
        RawJsonPayload::new(
            "openai",
            Bytes::from(json!({"id":SESSION_ID,"commands":{}}).to_string()),
        )
        .unwrap()
        .with_context(Map::from_iter([(
            "turn_metadata".into(),
            json!(metadata(0).to_string()),
        )])),
    ));
    for (id, request) in [
        (
            "req_response_correlation",
            planned_request("openai", generate),
        ),
        (
            "req_search_correlation",
            planned_provider_endpoint_request("openai", search),
        ),
    ] {
        let mut stream = provider
            .clone()
            .execute(request, attempt(id))
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    }
    let body = Bytes::from_static(br#"{ "prompt":"test", "future":1, "future":2 }"#);
    for kind in [ImageRequestKind::Generation, ImageRequestKind::Edit] {
        let operation = Operation::GenerateImage(ImageRequest::from_raw_json(
            kind,
            RawJsonPayload::new("openai", body.clone())
                .unwrap()
                .with_context(Map::from_iter([
                    ("image_turn_id".into(), json!("source-turn")),
                    ("turn_metadata".into(), json!(metadata(0).to_string())),
                ])),
        ));
        let mut stream = provider
            .clone()
            .execute(
                planned_provider_endpoint_request("openai", operation),
                attempt("req_image_correlation"),
            )
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    }
    let requests = server.received_requests().await.unwrap();
    let session = requests[0].headers["session-id"].to_str().unwrap();
    let thread = requests[0].headers["thread-id"].to_str().unwrap();
    assert_eq!(captured_request_body(&requests[1])["id"], session);
    let first = &requests[2].headers["x-codex-image-turn-id"];
    assert_eq!(first, "source-turn");
    for request in &requests[2..] {
        assert_eq!(request.body.as_slice(), body.as_ref());
        assert_eq!(&request.headers["x-codex-image-turn-id"], first);
    }
    for request in &requests[1..] {
        let metadata: Value =
            serde_json::from_str(request.headers["x-codex-turn-metadata"].to_str().unwrap())
                .unwrap();
        assert_eq!(metadata["session_id"], session);
        assert_eq!(metadata["thread_id"], thread);
        assert_eq!(metadata["turn_id"], first.to_str().unwrap());
        assert_eq!(metadata["parent_turn_id"], metadata["turn_id"]);
    }
}

#[tokio::test]
async fn internal_cache_keys_reference_the_scoped_source_thread_on_http_and_websocket() {
    for websocket in [false, true] {
        for (source, prefix, cache_id, linked) in [
            ("guardian_review", "guardian", THREAD_ID, true),
            ("guardian_classifier", "guardian-v2", THREAD_ID, true),
            ("guardian_classifier", "guardian-v2", SESSION_ID, false),
            ("guardian_classifier", "custom", THREAD_ID, false),
            ("ordinary", "guardian", THREAD_ID, false),
            (
                "memory_consolidation",
                "memory_consolidation",
                THREAD_ID,
                true,
            ),
            (
                "memory_consolidation",
                "memory_consolidation",
                SESSION_ID,
                false,
            ),
            ("ordinary", "memory_consolidation", THREAD_ID, false),
        ] {
            let cache = format!("{prefix}:{cache_id}");
            let subagent = if source == "memory_consolidation" {
                "memory_consolidation"
            } else {
                "guardian"
            };
            let body = capture_downstream_request(json!({
                "model":"gpt-5.4","input":[],"prompt_cache_key":cache,"client_metadata":{
                    "x-openai-subagent":subagent, "x-codex-parent-thread-id":THREAD_ID,
                    "x-codex-turn-metadata":json!({"thread_source":source, "guardian_classifier_source_thread_id":THREAD_ID}).to_string()
                }
            }), false, websocket, false).await;
            let parent = body["client_metadata"]["x-codex-parent-thread-id"]
                .as_str()
                .unwrap();
            let turn: Value = serde_json::from_str(
                body["client_metadata"]["x-codex-turn-metadata"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(turn["guardian_classifier_source_thread_id"], parent);
            if linked {
                assert_eq!(body["prompt_cache_key"], format!("{prefix}:{parent}"));
            } else {
                assert_scoped_id(body["prompt_cache_key"].as_str().unwrap(), &cache);
            }
        }
    }
}

#[tokio::test]
async fn cache_key_preserves_explicit_sharing_and_omission_within_a_client_account() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(CAPTURE_COMPLETED_SSE),
        )
        .expect(16)
        .mount(&server)
        .await;
    for (account, key) in [
        ("acct_scope_same", "key_cache_a"),
        ("acct_scope_new", "key_cache_a"),
        ("acct_scope_same", "key_cache_b"),
        ("acct_scope_same", "key_cache_a"),
    ] {
        let store = Arc::new(MemoryAccountStore::default());
        create_account(&store, account).await;
        let provider = provider_with_base_url(&store, server.uri());
        for (session, cache) in [
            (SESSION_ID, Some("shared")),
            (THREAD_ID, Some("shared")),
            (SESSION_ID, None),
            (SESSION_ID, Some("different")),
        ] {
            let mut body = json!({"model":"gpt-5.4", "input":[], "session_id":session});
            if let Some(cache) = cache {
                body["prompt_cache_key"] = json!(cache);
            }
            let payload = ProtocolPayload::json_object("openai", body.as_object().unwrap().clone())
                .unwrap()
                .with_context(Map::from_iter([("use_websocket".into(), json!(false))]));
            let mut stream = Arc::clone(&provider)
                .execute(
                    planned_request(
                        "openai",
                        Operation::Generate(GenerateRequest::from_protocol_payload(payload)),
                    ),
                    context_for_request(
                        RequestAttemptContext::new(
                            ModelRequestId::new("req_cache_scope").unwrap(),
                            ClientApiKeyId::new(key).unwrap(),
                        ),
                        CancellationToken::new(),
                    ),
                )
                .await
                .unwrap();
            while let Some(event) = stream.next().await {
                event.unwrap();
            }
        }
    }
    let bodies: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(captured_request_body)
        .collect();
    for group in bodies.as_chunks::<4>().0 {
        assert_scoped_id(group[0]["prompt_cache_key"].as_str().unwrap(), "shared");
        assert_eq!(group[0]["prompt_cache_key"], group[1]["prompt_cache_key"]);
        assert_ne!(group[0]["session_id"], group[1]["session_id"]);
        assert!(group[2].get("prompt_cache_key").is_none());
        assert_ne!(group[0]["prompt_cache_key"], group[3]["prompt_cache_key"]);
    }
    assert_ne!(bodies[0]["prompt_cache_key"], bodies[4]["prompt_cache_key"]);
    assert_ne!(bodies[0]["prompt_cache_key"], bodies[8]["prompt_cache_key"]);
    assert_eq!(
        bodies[0]["prompt_cache_key"],
        bodies[12]["prompt_cache_key"]
    );
}
