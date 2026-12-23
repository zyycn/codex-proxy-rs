//! 透传请求参数、独立端点业务头和原始 WebSocket 响应的网络回归

use super::*;

#[tokio::test]
async fn websocket_body_fields_stay_in_the_body_when_using_http_upstream() {
    let frame = r#"{"request_kind":"turn","tool_namespaces_info":{"workspace":{}}}"#;
    let body = json!({
        "model": "gpt-5.4", "input": "hello",
        "client_metadata": {"x-codex-turn-metadata": frame},
        "betaFeatures": "only-in-body", "includeTimingMetrics": "true"
    });
    let sent = capture_scoped_http_request(
        "req_frame_only",
        "acct_scope_same",
        "acct_scope_same",
        body.as_object().unwrap().clone(),
        Map::from_iter([(
            gateway_protocol::openai::WEBSOCKET_FRAME_CONTEXT_KEY.into(),
            json!(true),
        )]),
    )
    .await;
    for header in [
        "x-codex-turn-metadata",
        "x-codex-beta-features",
        "x-responsesapi-include-timing-metrics",
    ] {
        assert!(!sent.headers.contains_key(header), "{header}");
    }
    let sent_body = captured_request_body(&sent);
    let sent_frame = sent_body["client_metadata"]["x-codex-turn-metadata"]
        .as_str()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(sent_frame).unwrap(),
        serde_json::from_str::<Value>(frame).unwrap()
    );
    for key in ["betaFeatures", "includeTimingMetrics"] {
        assert_eq!(sent_body[key], body[key]);
    }
}

#[tokio::test]
async fn responses_options_follow_the_selected_upstream_on_both_transports() {
    let oauth_omissions = json!({
        "frequency_penalty": 0, "presence_penalty": 0, "top_p": 1,
        "chat_template_kwargs": {"enable_thinking": false}, "user": "example",
        "metadata": {"source": "example"}, "safety_identifier": "example",
        "truncation": "disabled", "stop_sequences": [], "prompt_cache_options": {}
    });
    let mut body = json!({
        "model": "gpt-5.4", "input": "hello",
        "max_output_tokens": 1, "max_completion_tokens": 32, "max_tokens": 64,
        "stream_options": {"include_usage": true, "reasoning_summary_delivery": "sequential_cutoff"},
        "client_metadata": {"user": "keep"},
        "tools": [{"type": "function", "name": "sample", "parameters": {
            "type": "object", "properties": {"top_p": {"type": "number"}}
        }}]
    });
    let omissions = oauth_omissions.as_object().unwrap();
    body.as_object_mut().unwrap().extend(omissions.clone());
    for api_key in [false, true] {
        for websocket in [false, true] {
            let sent = capture_downstream_request(body.clone(), api_key, websocket, false).await;
            for (field, value) in omissions {
                assert_eq!(
                    sent.get(field),
                    api_key.then_some(value),
                    "{field}, api_key={api_key}, websocket={websocket}"
                );
            }
            for field in ["max_output_tokens", "max_completion_tokens", "max_tokens"] {
                assert!(
                    sent.get(field).is_none(),
                    "{field}, api_key={api_key}, websocket={websocket}"
                );
            }
            if api_key {
                assert_eq!(sent["stream_options"], body["stream_options"]);
            } else {
                assert_eq!(
                    sent["stream_options"],
                    json!({"reasoning_summary_delivery": "sequential_cutoff"})
                );
            }
            assert_eq!(sent["client_metadata"]["user"], "keep");
            assert_eq!(sent["tools"], body["tools"]);
        }
    }
}

#[tokio::test]
async fn request_country_follows_the_selected_account_across_transports() {
    use OpenAiRequestCountry::{Custom, FollowLocation, Passthrough};
    let location = global_request_location();
    for (policy, location, input, oauth_country) in [
        (FollowLocation {}, None, None, Some(Value::Null)),
        (FollowLocation {}, Some(&location), None, Some(json!("NZ"))),
        (
            OpenAiRequestCountry::default(),
            Some(&location),
            Some(json!("CA")),
            Some(Value::Null),
        ),
        (Passthrough {}, Some(&location), None, None),
        (
            Passthrough {},
            Some(&location),
            Some(json!("CA")),
            Some(json!("CA")),
        ),
        (
            Custom {
                country: "JP".into(),
            },
            Some(&location),
            Some(Value::Null),
            Some(json!("JP")),
        ),
    ] {
        let mut body = json!({
            "model": "gpt-5.4", "input": "hello",
            "client_metadata": {"request_country": "business"},
            "tools": [{"type": "web_search"}],
        });
        if let Some(country) = &input {
            body["request_country"] = country.clone();
        }
        for api_key in [false, true] {
            let expected = if api_key { &input } else { &oauth_country };
            for websocket in [false, true] {
                let sent = capture_downstream_with_settings(
                    body.clone(),
                    api_key,
                    websocket,
                    false,
                    location.cloned(),
                    policy.clone(),
                    None,
                )
                .await;
                assert_eq!(
                    sent.get("request_country"),
                    expected.as_ref(),
                    "{policy:?}, api_key={api_key}, websocket={websocket}",
                );
                assert_eq!(
                    sent.pointer("/client_metadata/request_country"),
                    body.pointer("/client_metadata/request_country"),
                );
                assert_eq!(
                    sent.pointer("/tools/0/user_location/country")
                        .and_then(Value::as_str),
                    location.map(|location| location.country.as_str()),
                );
                assert_eq!(
                    sent.pointer("/tools/0/user_location/city")
                        .and_then(Value::as_str),
                    location.map(|location| location.city.as_str()),
                );
                assert_eq!(
                    sent.pointer("/tools/0/user_location/timezone")
                        .and_then(Value::as_str),
                    location.map(|location| location.timezone.name()),
                );
            }
        }
    }
}

#[tokio::test]
async fn codex_oauth_keeps_explicit_context_options() {
    let body = json!({
        "model": "gpt-5.4", "input": "hello",
        "truncation": "auto", "stop_sequences": ["end"],
        "prompt_cache_options": {"future_option": true}
    });
    let sent = capture_downstream_request(body.clone(), false, false, false).await;
    for key in ["truncation", "stop_sequences", "prompt_cache_options"] {
        assert_eq!(sent[key], body[key]);
    }
}

#[tokio::test]
async fn effort_values_reach_upstream_before_and_after_middleware() {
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
    let efforts = [
        json!(64),
        json!(0),
        json!("future-effort"),
        json!({"future": [1, true]}),
        json!(null),
        json!("x".repeat(65)),
    ];
    for rewritten in [false, true] {
        for effort in &efforts {
            let reasoning = json!({"effort":effort,"future_extension":true});
            let initial_reasoning = if rewritten {
                json!({"effort":"high"})
            } else {
                reasoning.clone()
            };
            let body = json!({"model":"gpt-5.4","input":"synthetic","reasoning":initial_reasoning});
            let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
                ProtocolPayload::json_object("openai", body.as_object().unwrap().clone())
                    .unwrap()
                    .with_context(Map::from_iter([("use_websocket".to_owned(), json!(false))])),
            ));
            let context = if rewritten {
                context_with_middleware(
                    "req_effort",
                    Arc::new(RecordingMiddleware {
                        observed: Arc::default(),
                        replacement: ("reasoning".to_owned(), reasoning.clone()),
                        request_headers: Vec::new(),
                    }),
                    FastMode::Default,
                )
            } else {
                context("req_effort", CancellationToken::new())
            };
            let mut stream = Arc::clone(&provider)
                .execute(planned_request("openai", operation), context)
                .await
                .unwrap();
            while let Some(event) = stream.next().await {
                event.unwrap();
            }
            let requests = server.received_requests().await.unwrap();
            assert_eq!(
                captured_request_body(requests.last().unwrap())["reasoning"],
                reasoning
            );
        }
    }
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        efforts.len() * 2
    );
}

#[tokio::test]
async fn responses_preserve_affinity_headers_without_synthesizing_codex_identity() {
    for empty_session in [false, true] {
        let mut headers = vec![json!([
            "x-conversation-id",
            STANDARD.encode("conversation")
        ])];
        let mut context = Map::new();
        if empty_session {
            context.insert("session_id".into(), json!(""));
            headers.push(json!(["session-id", STANDARD.encode("")]));
            headers.push(json!(["x-session-id", STANDARD.encode("session")]));
        }
        context.insert("opaque_request_headers".into(), Value::Array(headers));
        let sent = capture_scoped_http_request(
            "req_affinity_headers",
            "acct_scope_same",
            "acct_scope_same",
            json!({"model":"gpt-5.4", "input":"hello", "future_option":true})
                .as_object()
                .unwrap()
                .clone(),
            context,
        )
        .await;
        assert_eq!(sent.headers["x-conversation-id"], "conversation");
        if empty_session {
            assert_eq!(sent.headers["x-session-id"], "session");
        }
        assert!(
            sent.headers
                .get("session-id")
                .is_none_or(|value| value.is_empty())
        );
        let body = captured_request_body(&sent);
        assert_eq!(body["future_option"], true);
        assert!(body.get("prompt_cache_key").is_none());
        assert!(body.get("session_id").is_none());
    }
}

#[tokio::test]
async fn independent_endpoints_send_opaque_headers_without_client_identity() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"output":"ok"})))
        .mount(&server)
        .await;
    let provider = provider_with_base_url(&store, server.uri());
    let entries: Vec<_> = [
        ("x-future-business", "first"),
        ("x-future-business", "second"),
        ("x-session-id", "external-session"),
        ("x-conversation-id", "external-conversation"),
        ("x-codex-installation-id", "client-installation"),
        ("x-openai-account-routing-override", "client-route"),
        ("x-openai-fedramp", "true"),
        ("traceparent", "client-trace"),
        ("tracestate", "vendor=client"),
        ("sentry-trace", "sentry-client-trace"),
        ("baggage", "environment=synthetic"),
        ("authorization", "Bearer client-secret"),
        ("chatgpt-account-id", "client-account"),
        ("x-stainless-runtime", "client-runtime"),
        ("connection", "close"),
        ("x-codex-turn-state", "untrusted-state"),
        ("x-codex-turn-metadata", "untrusted-metadata"),
    ]
    .into_iter()
    .map(|(name, value)| json!([name, STANDARD.encode(value)]))
    .collect();
    for endpoint in [
        "/codex/images/generations",
        "/codex/images/edits",
        "/codex/alpha/search",
    ] {
        let raw = Bytes::from_static(
            br#"{ "id":"test-search", "prompt":"synthetic", "future":1, "future":2 }"#,
        );
        let payload = RawJsonPayload::new("openai", raw.clone())
            .unwrap()
            .with_context(Map::from_iter([(
                "opaque_request_headers".to_owned(),
                json!(entries),
            )]));
        let operation = if endpoint.ends_with("search") {
            Operation::Search(StandaloneSearchRequest::from_raw_json(payload))
        } else {
            Operation::GenerateImage(ImageRequest::from_raw_json(
                if endpoint.ends_with("edits") {
                    ImageRequestKind::Edit
                } else {
                    ImageRequestKind::Generation
                },
                payload,
            ))
        };
        let mut stream = Arc::clone(&provider)
            .execute(
                planned_provider_endpoint_request("openai", operation),
                context("req_opaque_headers", CancellationToken::new()),
            )
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        let sent = requests.last().unwrap();
        assert_eq!(sent.url.path(), endpoint);
        assert!(!sent.headers.contains_key("x-codex-installation-id"));
        assert!(
            !sent
                .headers
                .contains_key("x-openai-account-routing-override")
        );
        for (name, expected) in [
            ("x-session-id", "external-session"),
            ("x-conversation-id", "external-conversation"),
            ("x-openai-fedramp", "true"),
            ("traceparent", "client-trace"),
            ("tracestate", "vendor=client"),
            ("sentry-trace", "sentry-client-trace"),
            ("baggage", "environment=synthetic"),
        ] {
            assert_eq!(sent.headers[name], expected);
        }
        if endpoint.ends_with("search") {
            assert_scoped_search_body(&sent.body, &raw);
        } else {
            assert_eq!(sent.body, raw);
        }
        assert_eq!(
            captured_header_values(sent, "x-future-business"),
            vec![b"first".to_vec(), b"second".to_vec()]
        );
        assert!(
            !captured_header_values(sent, "authorization")
                .contains(&b"Bearer client-secret".to_vec())
        );
        assert!(
            !captured_header_values(sent, "chatgpt-account-id")
                .contains(&b"client-account".to_vec())
        );
        assert!(captured_header_values(sent, "x-stainless-runtime").is_empty());
        assert!(captured_header_values(sent, "x-codex-turn-state").is_empty());
        assert!(captured_header_values(sent, "x-codex-turn-metadata").is_empty());
        assert!(!captured_header_values(sent, "connection").contains(&b"close".to_vec()));
    }
}

#[tokio::test]
async fn websocket_messages_preserve_text_and_metadata_despite_unrecognized_json() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        provider_with_base_url(&store, format!("http://{}", listener.local_addr().unwrap()));
    let messages = vec![
        "{ \"type\" : \"future.event\", \"extension\" : { \"escaped\" : \"\\u0061\", \"number\" : 1e3 } }\r\n".to_owned(),
        json!({"type":"response.metadata","headers":{"x-codex-turn-state":"synthetic-state"},"metadata":{"type":"safety_buffering","use_cases":["cyber"],"reasons":["user_risk"],"future":true}}).to_string(),
        format!("{{\"type\":\"future.deep\",\"extension\":{}0{}}}", "[".repeat(140), "]".repeat(140)),
        json!({"type":"future.large","extension":"z".repeat(64 * 1024)}).to_string(),
        "future non-JSON text".to_owned(), "[DONE]".to_owned(),
        r#"{"type":42,"future":true}"#.to_owned(),
    ];
    let sent = messages.clone();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = accept_codex_test_websocket(socket).await;
        socket.next().await.unwrap().unwrap();
        socket.send(Message::Text(json!({"type":"response.created","response":{"id":"resp_raw","model":"gpt-5.4","status":"in_progress","output":[]}}).to_string().into())).await.unwrap();
        for message in sent {
            socket.send(Message::Text(message.into())).await.unwrap();
        }
        socket.send(Message::Text(json!({"type":"response.completed","response":{"id":"resp_raw","model":"gpt-5.4","status":"completed","output":[],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}).to_string().into())).await.unwrap();
    });
    let mut stream = provider
        .execute(
            planned_request("openai", generate_operation()),
            context("req_raw_ws", CancellationToken::new()),
        )
        .await
        .unwrap();
    let mut delivered = Vec::new();
    let mut completed = false;
    while let Some(event) = stream.next().await {
        let event = event.unwrap();
        completed |= event
            .canonical_facts()
            .iter()
            .any(|event| matches!(event, GatewayEvent::Completed(_)));
        if let Some(wire) = event.wire_event()
            && let Some(raw) = wire.raw_websocket_message()
        {
            if let Ok(value) = serde_json::from_str::<Value>(raw) {
                assert_eq!(wire.data(), &value);
            } else {
                assert!(!wire.has_json_data());
            }
            delivered.push(raw.to_owned());
        }
    }
    server.await.unwrap();
    assert!(completed);
    assert_eq!(&delivered[1..delivered.len() - 1], messages);
}

#[tokio::test]
async fn http_preserves_raw_frames_and_delivers_unterminated_completion_once() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, "acct_provider_contract").await;
    let upstream = MockServer::start().await;
    let created = "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_tail\",\"model\":\"gpt-5.4\"}}\n\n";
    let future =
        "id: 7\r\ndata: { \"type\": \"future.event\", \"extension\": \"\\u0061\" }\r\n\r\n";
    let completed = r#"data: {"type":"response.completed","response":{"id":"resp_tail","model":"gpt-5.4","status":"completed","output":[],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}"#;
    let limits =
        r#"data: {"type":"codex\u002erate_limits","rate_limits":{"primary":{"used_percent":50}}}"#;
    Mock::given(method("POST"))
        .and(path("/codex/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("{created}{future}{limits}\n\n{completed}"),
            "text/event-stream",
        ))
        .expect(1)
        .mount(&upstream)
        .await;
    let mut stream = provider_with_base_url(&store, upstream.uri())
        .execute(
            planned_request("openai", http_generate_operation()),
            context("req_tail", CancellationToken::new()),
        )
        .await
        .unwrap();
    let mut delivered = Vec::new();
    let mut completions = 0;
    while let Some(event) = stream.next().await {
        let event = event.unwrap();
        completions += event
            .canonical_facts()
            .iter()
            .filter(|fact| matches!(fact, GatewayEvent::Completed(_)))
            .count();
        if let Some(raw) = event.wire_event().and_then(|wire| wire.raw_sse_frame()) {
            delivered.push(raw.clone());
        }
    }
    assert_eq!(
        delivered,
        [created.as_bytes(), future.as_bytes(), completed.as_bytes()]
    );
    assert_eq!(completions, 1);
}

#[tokio::test]
async fn none_effort_follows_the_selected_models_catalog_on_both_transports() {
    for (levels, expected) in [
        (&["high", "minimal", "low"][..], "low"),
        (&["high", "medium"], "none"),
        (&["low", "none"], "none"),
        (&[], "none"),
    ] {
        let levels: Vec<_> = levels
            .iter()
            .map(|effort| json!({"effort": effort}))
            .collect();
        let catalog = json!({"models":[
            {"slug":"client-alias","display_name":"alias","supported_reasoning_levels":[{"effort":"minimal"}]},
            {"slug":"gpt-5.4","display_name":"target","supported_reasoning_levels":levels}
        ]});
        let body = json!({
            "model":"client-alias", "reasoning":{"effort":"none","summary":"auto"},
            "input":[
                {"type":"configuration_update","reasoning":{"effort":"none","other":1}},
                {"type":"configuration_update","reasoning":{"effort":"high"}},
                {"type":"configuration_update","reasoning":{"effort":"none"}},
                {"type":"configuration_update","reasoning":{"summary":"auto"}},
                {"type":"future","reasoning":{"effort":"none"}}
            ]
        });
        let mut expected_input = body["input"].clone();
        for index in [0, 2] {
            expected_input[index]["reasoning"]["effort"] = json!(expected);
        }
        for api_key in [false, true] {
            for websocket in [false, true] {
                let sent = capture_downstream_with_settings(
                    body.clone(),
                    api_key,
                    websocket,
                    false,
                    None,
                    Default::default(),
                    Some(catalog.clone()),
                )
                .await;
                assert_eq!(sent["model"], "gpt-5.4");
                assert_eq!(
                    sent["reasoning"],
                    json!({"effort":expected,"summary":"auto"})
                );
                assert_eq!(sent["input"], expected_input);
            }
        }
    }
}

#[tokio::test]
async fn default_cyber_follows_the_oauth_models_catalog_on_both_transports() {
    for (programs, standard) in [
        (None, false),
        (Some(Value::Null), false),
        (Some(json!({})), false),
        (Some(json!({"cyber": null})), false),
        (Some(json!({"cyber": []})), false),
        (
            Some(json!({"cyber": ["daybreak_blue", "daybreak_red"]})),
            false,
        ),
        (Some(json!({"cyber": ["standard", "daybreak_blue"]})), true),
    ] {
        let mut model = json!({"slug":"gpt-5.4", "display_name":"target"});
        if let Some(programs) = programs {
            model["available_access_programs"] = programs;
        }
        let catalog = json!({"models":[
            {"slug":"client-alias", "display_name":"alias",
             "available_access_programs":{"cyber":["standard"]}},
            model
        ]});
        for api_key in [false, true] {
            for websocket in [false, true] {
                let sent = capture_downstream_with_settings(
                    json!({"model":"client-alias", "input":"hello"}),
                    api_key,
                    websocket,
                    false,
                    None,
                    Default::default(),
                    Some(catalog.clone()),
                )
                .await;
                assert_eq!(sent["model"], "gpt-5.4");
                assert_eq!(
                    sent.get("access_programs"),
                    (standard && !api_key).then_some(&json!({"cyber":"standard"})),
                    "api_key={api_key}, websocket={websocket}, catalog={catalog}"
                );
            }
        }
    }
}

#[tokio::test]
async fn explicit_cyber_programs_are_preserved_on_both_transports() {
    let catalog = json!({"models":[{"slug":"gpt-5.4", "display_name":"target",
        "available_access_programs":{"cyber":["standard","daybreak_blue","daybreak_red"]}}]});
    for programs in [
        Value::Null,
        json!({}),
        json!({"cyber":"standard"}),
        json!({"cyber":"daybreak_blue"}),
        json!({"cyber":"daybreak_red"}),
        json!({"cyber":"future", "other":{"enabled":true}}),
    ] {
        for api_key in [false, true] {
            for websocket in [false, true] {
                let sent = capture_downstream_with_settings(
                    json!({"model":"gpt-5.4", "input":"hello", "access_programs":programs}),
                    api_key,
                    websocket,
                    false,
                    None,
                    Default::default(),
                    Some(catalog.clone()),
                )
                .await;
                assert_eq!(sent["access_programs"], programs);
            }
        }
    }
}

#[tokio::test]
async fn prewarm_and_unknown_catalog_do_not_invent_cyber_programs() {
    let catalog = json!({"models":[{"slug":"gpt-5.4", "display_name":"target",
        "available_access_programs":{"cyber":["standard"]}}]});
    for (generate, catalog) in [(false, Some(catalog)), (true, None)] {
        let sent = capture_downstream_with_settings(
            json!({"model":"gpt-5.4", "input":[], "generate":generate}),
            false,
            true,
            false,
            None,
            Default::default(),
            catalog,
        )
        .await;
        assert!(sent.get("access_programs").is_none(), "generate={generate}");
    }
}

#[tokio::test]
async fn responses_service_tiers_reach_each_upstream_on_both_transports() {
    for tier in [
        None,
        Some(Value::Null),
        Some(json!("auto")),
        Some(json!("default")),
        Some(json!("priority")),
        Some(json!("flex")),
    ] {
        for api_key in [false, true] {
            for websocket in [false, true] {
                let mut body = json!({"model":"gpt-5.4","input":"hello"});
                if let Some(tier) = &tier {
                    body["service_tier"] = tier.clone();
                }
                let sent = capture_downstream_request(body, api_key, websocket, false).await;
                assert_eq!(
                    sent.get("service_tier"),
                    tier.as_ref(),
                    "api_key={api_key}, websocket={websocket}"
                );
            }
        }
    }
}
