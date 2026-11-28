//! 验证生成请求保留不透明正文，并按协议解析能力与转换边界

use bytes::Bytes;
use gateway_core::operation::{
    Feature, GenerateRequest, ImageRequest, ImageRequestKind, Operation, OperationKind,
    ProtocolPayload, ProviderHttpHeader, ProviderHttpMethod, ProviderHttpRequest,
    ProviderSessionState, RawHttpPayload, RawJsonPayload, StandaloneSearchRequest,
    TokenCountRequest,
};
use serde_json::{Map, Value, json};

fn generate(body: Value) -> GenerateRequest {
    let body = body.as_object().expect("request object").clone();
    GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", body).expect("OpenAI payload"),
    )
}

#[test]
fn raw_generate_body_tracks_the_document_used_for_permissions_after_middleware() {
    let original = Bytes::from_static(br#"{ "tools": [], "contents": [] }"#);
    let payload = ProtocolPayload::from_json_bytes("genai", original.clone()).unwrap();
    let request = Operation::Generate(GenerateRequest::from_protocol_payload(payload));
    let request = request.replace_protocol_wire(None, Map::new()).unwrap();
    assert_eq!(request.middleware_body().unwrap(), original);

    let replaced = Bytes::from_static(br#"{ "tools": [{"functionDeclarations":[{"name":"f"}]}] }"#);
    let request = request
        .replace_protocol_wire(Some(replaced.clone()), Map::new())
        .unwrap();
    assert!(
        request
            .capability_requirements()
            .features()
            .contains(&Feature::Tools)
    );
    assert_eq!(request.middleware_body().unwrap(), replaced);
}

fn image(kind: ImageRequestKind, body: Value) -> ImageRequest {
    ImageRequest::from_raw_json(
        kind,
        RawJsonPayload::new(
            "openai",
            Bytes::from(serde_json::to_vec(&body).expect("image JSON")),
        )
        .expect("OpenAI payload"),
    )
}

#[test]
fn generate_request_should_keep_client_body_opaque_and_redacted() {
    let secret = "private prompt body";
    let body = json!({
        "model": "gpt-test",
        "input": [{"type": "message", "role": "user", "content": secret}],
        "future_provider_field": {"keep": true},
    });
    let request = generate(body.clone());

    assert_eq!(
        request.protocol_payload().body(),
        body.as_object().expect("request object")
    );
    assert!(!format!("{request:?}").contains(secret));
}

#[test]
fn capability_requirements_should_read_known_openai_fields_without_rewriting_body() {
    let request = generate(json!({
        "model": "gpt-test",
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{"type": "input_image", "image_url": "https://example.invalid/image.png"}],
        }],
        "tools": [{"type": "function", "name": "lookup"}],
        "reasoning": {"effort": "future-level"},
        "text": {"format": {"type": "json_schema", "name": "result", "schema": {}}},
        "previous_response_id": "resp_previous",
        "max_output_tokens": 1024,
    }));
    let requirements = Operation::Generate(request).capability_requirements();

    assert_eq!(requirements.requested_output_tokens(), Some(1024));
    assert!(requirements.features().contains(&Feature::Tools));
    assert!(requirements.features().contains(&Feature::Vision));
    assert!(requirements.features().contains(&Feature::Reasoning));
    assert!(requirements.features().contains(&Feature::JsonSchema));
    assert!(
        requirements
            .features()
            .contains(&Feature::NativeContinuation)
    );
}

#[test]
fn middleware_protocol_change_keeps_source_capability_facts_without_interpreting_target_json() {
    let operation = Operation::Generate(generate(json!({
        "model":"gpt-test",
        "input":[{"type":"message","role":"user","content":[{
            "type":"input_image","image_url":"https://example.invalid/image.png"
        }]}],
        "tools":[{"type":"function","name":"lookup"}],
        "reasoning":{"effort":"future-level"},
        "text":{"format":{"type":"json_schema","name":"result","schema":{}}},
        "previous_response_id":"resp_previous",
        "max_output_tokens":1024
    })));
    let source_requirements = operation.capability_requirements();
    let translated = operation
        .replace_middleware_wire(
            "openai_chat_completions",
            Bytes::from_static(
                br#"{"model":"gpt-test","messages":[{"role":"user","content":"hello"}],"max_completion_tokens":1024}"#,
            ),
        )
        .expect("direct translation");

    assert_eq!(translated.protocol(), "openai_chat_completions");
    assert_eq!(translated.capability_requirements(), source_requirements);
    let replaced = translated
        .replace_protocol_wire(
            Some(Bytes::from_static(
                br#"{"model":"gpt-test","messages":[{"role":"user","content":"enriched"}]}"#,
            )),
            Map::new(),
        )
        .expect("post-translation processing");
    assert_eq!(replaced.capability_requirements(), source_requirements);
}

#[test]
fn middleware_processing_recomputes_requirements_but_protocol_change_is_direct_once() {
    let operation = Operation::Generate(generate(json!({
        "model":"gpt-test",
        "input":"hello"
    })));
    let enriched = operation
        .replace_middleware_wire(
            "openai",
            Bytes::from_static(br#"{"model":"gpt-test","input":"hello","max_output_tokens":64}"#),
        )
        .expect("same-protocol middleware processing");
    assert_eq!(
        enriched.capability_requirements().requested_output_tokens(),
        Some(64)
    );
    let translated = enriched
        .replace_middleware_wire(
            "openai_chat_completions",
            Bytes::from_static(
                br#"{"model":"gpt-test","messages":[{"role":"user","content":"hello"}],"max_completion_tokens":64}"#,
            ),
        )
        .expect("first direct translation");
    assert!(
        translated
            .replace_middleware_wire(
                "anthropic_messages",
                Bytes::from_static(br#"{"model":"gpt-test","messages":[]}"#),
            )
            .is_err()
    );
}

#[test]
fn prompt_cache_and_image_generation_should_be_read_from_raw_body() {
    let request = generate(json!({
        "model": "gpt-test",
        "prompt_cache_key": "private-cache-route",
        "tools": [{"type": "image_generation"}],
    }));

    assert_eq!(request.prompt_cache_key(), Some("private-cache-route"));
    assert!(request.image_generation_requested());
    assert!(!format!("{request:?}").contains("private-cache-route"));
}

#[test]
fn image_generation_fact_tracks_body_replacement_and_ignores_context() {
    let operation = Operation::Generate(generate(json!({"input":"hello"})));
    let operation = operation
        .replace_protocol_wire(
            Some(Bytes::from_static(
                br#"{"tools":[{"type":"image_generation"}]}"#,
            )),
            Map::new(),
        )
        .unwrap();
    assert!(operation.image_generation_requested());
    let operation = operation
        .replace_protocol_wire(None, Map::from_iter([("tools".to_owned(), json!([]))]))
        .unwrap();
    assert!(operation.image_generation_requested());
    let operation = operation
        .replace_protocol_wire(
            Some(Bytes::from_static(br#"{"input":"hello"}"#)),
            Map::new(),
        )
        .unwrap();
    assert!(!operation.image_generation_requested());
}

#[test]
fn image_generation_fact_survives_cross_protocol_translation() {
    let operation = Operation::Generate(generate(json!({"tools":[{"type":"image_generation"}]})));
    let translated = operation
        .replace_middleware_wire(
            "openai_chat_completions",
            Bytes::from_static(br#"{"model":"gpt-test","messages":[]}"#),
        )
        .unwrap();
    assert!(translated.image_generation_requested());
    let replaced = translated
        .replace_protocol_wire(Some(Bytes::from_static(br#"{"messages":[]}"#)), Map::new())
        .unwrap();
    assert!(replaced.image_generation_requested());
}

#[test]
fn protocol_payload_context_should_be_opaque_and_separate_from_wire_body() {
    let secret = "connection-only-value";
    let mut body = Map::new();
    body.insert("model".to_owned(), Value::from("gpt-test"));
    let mut context = Map::new();
    context.insert("turn_state".to_owned(), Value::from(secret));
    let payload = ProtocolPayload::json_object("openai", body)
        .expect("protocol payload is valid")
        .with_context(context);

    assert_eq!(
        payload.context().get("turn_state"),
        Some(&Value::from(secret))
    );
    assert!(!format!("{payload:?}").contains(secret));
}

#[test]
fn provider_session_state_should_only_be_visible_to_its_provider() {
    let request = generate(json!({"model": "gpt-test"})).with_provider_session_state(
        ProviderSessionState::new(
            "xai",
            Map::from_iter([("session_id".to_owned(), json!("s"))]),
        )
        .expect("xAI state"),
    );

    assert!(request.provider_session_state("xai").is_some());
    assert!(request.provider_session_state("openai").is_none());
}

#[test]
fn operation_kind_should_remain_stable() {
    let generate = Operation::Generate(generate(json!({"model": "gpt-test"})));
    let image = Operation::GenerateImage(image(
        ImageRequestKind::Generation,
        json!({"model": "gpt-image-2", "prompt": "draw"}),
    ));
    let search = Operation::Search(StandaloneSearchRequest::from_raw_json(
        RawJsonPayload::new(
            "openai",
            Bytes::from_static(br#"{ "model":"gpt-test", "commands":{} }"#),
        )
        .expect("OpenAI search payload"),
    ));
    let count = Operation::CountTokens(TokenCountRequest::from_raw_json(
        RawJsonPayload::new("token-count", Bytes::from_static(br#"{"input":"hello"}"#))
            .expect("token count payload"),
    ));
    let provider_http = Operation::ProviderHttp(
        ProviderHttpRequest::new(
            "inspect",
            ProviderHttpMethod::Post,
            Some("mode=future".to_owned()),
            vec![ProviderHttpHeader::new(
                "x_opaque.extension",
                Bytes::from_static(b"private-header"),
            )],
            RawHttpPayload::new("provider-http", Bytes::from_static(b"private-body"))
                .expect("provider HTTP payload"),
        )
        .expect("provider HTTP request"),
    );

    assert_eq!(generate.kind(), OperationKind::Generate);
    assert_eq!(image.kind(), OperationKind::GenerateImage);
    assert_eq!(search.kind(), OperationKind::Search);
    assert_eq!(count.kind(), OperationKind::CountTokens);
    assert_eq!(provider_http.kind(), OperationKind::ProviderHttp);
    assert_eq!(OperationKind::Search.as_str(), "search");
    assert_eq!(OperationKind::CountTokens.as_str(), "count_tokens");
    assert_eq!(OperationKind::ProviderHttp.as_str(), "provider_http");
    assert!(image.image_generation_requested());
    assert!(!search.image_generation_requested());
    assert!(!format!("{provider_http:?}").contains("private-header"));
    assert!(!format!("{provider_http:?}").contains("private-body"));
}

#[test]
fn provider_http_should_reject_urls_controls_and_unbounded_headers() {
    let payload =
        || RawHttpPayload::new("provider-http", Bytes::new()).expect("provider HTTP payload");
    for name in ["", "bad header", "bad:header", "x\r\nheader"] {
        assert!(
            ProviderHttpRequest::new(
                "models",
                ProviderHttpMethod::Get,
                None,
                vec![ProviderHttpHeader::new(name, Bytes::from_static(b"value"))],
                payload(),
            )
            .is_err()
        );
    }
    assert!(
        ProviderHttpRequest::new(
            "https://example.invalid/models",
            ProviderHttpMethod::Get,
            None,
            Vec::new(),
            payload(),
        )
        .is_err()
    );
    assert!(
        ProviderHttpRequest::new(
            "models",
            ProviderHttpMethod::Get,
            Some("ok=1\r\ninjected=1".to_owned()),
            Vec::new(),
            payload(),
        )
        .is_err()
    );
    assert!(
        ProviderHttpRequest::new(
            "models",
            ProviderHttpMethod::Get,
            None,
            vec![ProviderHttpHeader::new(
                "x-large",
                Bytes::from(vec![b'x'; 8 * 1024 + 1]),
            )],
            payload(),
        )
        .is_err()
    );
}

#[test]
fn standalone_search_should_keep_raw_body_and_context_opaque() {
    let body = Bytes::from_static(
        br#"{ "model":"gpt-future", "commands":{}, "future":9007199254740993, "future":2 }"#,
    );
    let secret = "private-turn-metadata";
    let payload = RawJsonPayload::new("openai", body.clone())
        .expect("OpenAI search payload")
        .with_context(Map::from_iter([(
            "turn_metadata".to_owned(),
            Value::String(secret.to_owned()),
        )]));
    let request = StandaloneSearchRequest::from_raw_json(payload);

    assert_eq!(request.payload().body(), &body);
    assert_eq!(
        request.payload().context().get("turn_metadata"),
        Some(&Value::String(secret.to_owned()))
    );
    assert!(!format!("{request:?}").contains(secret));
    assert!(!format!("{request:?}").contains("gpt-future"));
}

#[test]
fn image_request_should_preserve_generation_and_edit_payloads_opaque() {
    let generation_body = json!({
        "model": "gpt-image-2",
        "prompt": "draw",
        "future_official_field": {"keep": true},
    });
    let edit_body = json!({
        "model": "gpt-image-2",
        "images": [{"image_url": "data:image/png;base64,AAAA"}],
        "prompt": "edit",
        "future_official_field": [1, 2, 3],
    });
    let generation = image(ImageRequestKind::Generation, generation_body.clone());
    let edit = image(ImageRequestKind::Edit, edit_body.clone());

    assert_eq!(generation.kind(), ImageRequestKind::Generation);
    assert_eq!(edit.kind(), ImageRequestKind::Edit);
    assert_eq!(
        serde_json::from_slice::<Value>(generation.payload().body()).expect("generation JSON"),
        generation_body
    );
    assert_eq!(
        serde_json::from_slice::<Value>(edit.payload().body()).expect("edit JSON"),
        edit_body
    );
    assert!(!format!("{edit:?}").contains("data:image/png"));
}

#[test]
fn chat_source_survives_the_one_authorized_wire_translation() {
    let original = serde_json::json!({"model":"shared", "messages":[{"role":"user","content":"hello"}], "max_completion_tokens":1024});
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object(
            gateway_protocol::chat_completions::CHAT_PROTOCOL,
            original.as_object().unwrap().clone(),
        )
        .unwrap(),
    ));
    let requirements = operation.capability_requirements();
    let translated = operation.translate_protocol_wire("anthropic", Bytes::from_static(br#"{"model":"shared","messages":[{"role":"user","content":"hello"}],"max_tokens":1024}"#)).unwrap();
    let Operation::Generate(generate) = &translated else {
        unreachable!()
    };
    assert_eq!(
        generate.source_protocol(),
        gateway_protocol::chat_completions::CHAT_PROTOCOL
    );
    assert_eq!(generate.protocol_payload().protocol(), "anthropic");
    assert_eq!(translated.capability_requirements(), requirements);
    let replaced = translated
        .replace_protocol_wire(None, serde_json::Map::new())
        .unwrap();
    let Operation::Generate(generate) = &replaced else {
        unreachable!()
    };
    assert_eq!(
        generate.source_protocol(),
        gateway_protocol::chat_completions::CHAT_PROTOCOL
    );
    assert!(
        replaced
            .translate_protocol_wire("genai", Bytes::from_static(b"{}"))
            .is_err()
    );
}

#[test]
fn unmatched_prompt_prefixes_do_not_allocate_for_large_histories() {
    use gateway_core::{identity::ProviderKind, settings::prompt_rewrite::CompiledPromptRewrite};
    use gateway_protocol::prompt_rewrite::plan;
    let body = serde_json::json!({"instructions": "Custom instructions", "input": "x".repeat(1024 * 1024)});
    let body = body.as_object().unwrap();
    let rules = CompiledPromptRewrite::new(
        serde_json::from_value(json!([{
            "name":"客户端身份", "matchMode":"prefix", "pattern":"Unknown", "replacement":"Changed"
        }]))
        .unwrap(),
    )
    .unwrap()
    .for_provider(&ProviderKind::new("openai").unwrap())
    .unwrap();
    let stats = allocation_counter::measure(|| {
        for _ in 0..1000 {
            assert!(
                plan("openai", std::hint::black_box(body), |text| rules
                    .replace_prefix(text))
                .is_none()
            );
        }
    });
    assert_eq!(stats.count_total, 0);
}
