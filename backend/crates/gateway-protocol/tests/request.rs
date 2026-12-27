//! 验证不同协议的共享请求事实

use gateway_protocol::request::{request_facts, request_observation};

#[test]
fn string_digests_require_exact_matches_for_fields_with_identical_samples() {
    use gateway_protocol::request::JsonBodyBuffer;
    use sha2::{Digest, Sha256};

    let original = "长文本".repeat(2048);
    // 两个字段的长度和首、中、尾采样相同，差异位于正文三分之一处
    let mut other = original.clone();
    let offset = original.len() / 3;
    other.replace_range(offset..offset + 3, "改");
    let mut edited = original.clone();
    edited.replace_range(120..123, "中");
    let fields = [&original, &other];
    let source = serde_json::to_vec(&fields).unwrap();
    for width in [137, source.len()] {
        let mut buffer = JsonBodyBuffer::default();
        for chunk in source.chunks(width) {
            buffer.append(chunk, source.len());
        }
        let (bytes, digests) = buffer.finish();
        assert_eq!(bytes, source);
        let index = digests.unwrap();
        assert!(!bytes.is_unique());
        for _ in 0..2 {
            assert!(index.lookup(edited.as_bytes()).is_none());
            // 冲突时允许回退重算，但命中的摘要必须属于对应字段
            let mut hit = false;
            for field in fields {
                if let Some(digest) = index.lookup(field.as_bytes()) {
                    assert_eq!(digest, <[u8; 32]>::from(Sha256::digest(field.as_bytes())));
                    hit = true;
                }
            }
            assert!(hit);
        }
        drop(index);
        assert!(bytes.is_unique());
    }
}

#[test]
fn string_digests_require_exact_bytes_even_after_chunk_splits_or_edits() {
    use gateway_protocol::request::JsonBodyBuffer;
    use sha2::{Digest, Sha256};

    let original = "大".repeat(12_000);
    let mut edited = original.clone();
    edited.replace_range(120..123, "中");
    let other = "y".repeat(16 * 1024);
    let json =
        serde_json::json!({"items":["short",original,other],"extra":"escaped\"value"}).to_string();
    for width in [1, 37, 8192, 16_384, 32_768, json.len()] {
        let mut body = JsonBodyBuffer::default();
        for chunk in json.as_bytes().chunks(width) {
            body.append(chunk, usize::MAX);
        }
        let (bytes, index) = body.finish();
        assert_eq!(bytes, json);
        let index = index.unwrap();
        for s in [&original, &other] {
            assert_eq!(
                index.lookup(s.as_bytes()),
                Some(Sha256::digest(s.as_bytes()).into())
            );
        }
        assert_eq!(index.lookup(edited.as_bytes()), None);
        assert_eq!(index.lookup(b"short"), None);
    }
}

#[test]
fn string_digests_skip_escaped_fragments_and_distinguish_equal_length_fields() {
    use gateway_protocol::request::JsonBodyBuffer;
    use sha2::{Digest, Sha256};

    let fragment = "a".repeat(8192);
    let suffix = "b".repeat(8192);
    let escaped = format!("{fragment}\n\\\"{suffix}");
    let fields = [
        format!("0{fragment}x"),
        format!("1{fragment}x"),
        format!("0{fragment}y"),
    ];
    let wire = serde_json::json!([escaped, fields]).to_string();
    for width in [1, 4096, 8195, wire.len()] {
        let mut body = JsonBodyBuffer::default();
        for chunk in wire.as_bytes().chunks(width) {
            body.append(chunk, usize::MAX);
        }
        let (bytes, index) = body.finish();
        assert_eq!(bytes, wire);
        let index = index.unwrap();
        for field in &fields {
            assert_eq!(
                index.lookup(field.as_bytes()),
                Some(Sha256::digest(field.as_bytes()).into())
            );
        }
        for skipped in [&escaped, &fragment, &suffix] {
            assert_eq!(index.lookup(skipped.as_bytes()), None);
        }
    }
}

#[test]
fn token_count_observation_uses_the_nested_generation_request() {
    for (body, expected) in [
        (
            serde_json::json!({"generationConfig":{"thinkingConfig":{"thinkingLevel":"MEDIUM"}}}),
            Some("medium"),
        ),
        (
            serde_json::json!({"generation_config":{"thinking_config":{"thinking_level":"HIGH"}}}),
            Some("high"),
        ),
        (
            serde_json::json!({"generationConfig":{"thinkingConfig":{"thinkingLevel":"HIGH"}},"generateContentRequest":{"generationConfig":{"thinkingConfig":{"thinkingLevel":"MEDIUM"}}}}),
            Some("medium"),
        ),
        (
            serde_json::json!({"generationConfig":{"thinkingConfig":{"thinkingLevel":"HIGH"}},"generateContentRequest":{"contents":[]}}),
            None,
        ),
        (
            serde_json::json!({"generate_content_request":{"generation_config":{"thinking_config":{"thinking_level":"HIGH"}}}}),
            Some("high"),
        ),
    ] {
        let observation = gateway_protocol::request::token_count_observation(
            "genai",
            body.as_object().unwrap(),
            &Default::default(),
        );
        assert_eq!(observation.reasoning_effort.as_deref(), expected);
    }
}
use serde_json::{Map, json};

#[test]
fn messages_facts_include_images_inside_tool_results() {
    let body = json!({"max_tokens":0,"messages":[{"role":"user","content":[{"type":"tool_result","content":[{"type":"image","source":{"type":"url","url":"https://example.com/image.png"}}]}]}],"tools":[{"name":"search"}],"thinking":{"type":"adaptive"},"output_config":{"format":{"type":"json_schema","schema":{"type":"object"}}}});
    let facts = request_facts("anthropic", body.as_object().expect("请求正文"));
    assert_eq!(facts.max_output_tokens, Some(0));
    assert!(facts.vision && facts.tools && facts.reasoning && facts.json_schema);
    assert!(!facts.native_continuation);
}

#[test]
fn responses_facts_keep_native_continuation_separate_from_history() {
    let body = json!({"max_output_tokens":123,"input":[],"previous_response_id":"resp_1"});
    let facts = request_facts("openai", body.as_object().expect("请求正文"));
    assert_eq!(facts.max_output_tokens, Some(123));
    assert!(facts.native_continuation);
    assert!(!facts.tools && !facts.vision && !facts.reasoning && !facts.json_schema);
}

#[test]
fn required_search_depends_on_the_protocol_and_tool_choice() {
    let facts =
        |protocol, body: serde_json::Value| request_facts(protocol, body.as_object().unwrap());
    let declared = json!({"tools":[{"type":"web_search"}]});
    assert!(!facts("openai", declared.clone()).requires_web_search);
    let mut required = declared;
    required["tool_choice"] = json!("required");
    assert!(facts("openai", required).requires_web_search);
    let chat = json!({"web_search_options":{}});
    assert!(facts("chat_completions", chat.clone()).requires_web_search);
    assert!(!facts("openai", chat).requires_web_search);
    for options in [json!(null), json!(false)] {
        assert!(
            !facts("chat_completions", json!({"web_search_options":options})).requires_web_search
        );
    }
}

#[test]
fn unknown_protocol_leaves_capability_fields_to_its_owner() {
    let body = json!({"tools":["editor"],"max_tokens":512,"input":[{"role":"user",
        "content":[{"type":"input_image","image_url":"https://example.invalid/image.png"}]}]});
    assert_eq!(
        request_facts("private", body.as_object().unwrap()),
        Default::default()
    );
}

#[test]
fn responses_vision_uses_message_content_and_tool_outputs() {
    let part = json!({"type":"input_image","image_url":"https://example.invalid/image.png"});
    for item in [
        json!({"role":"user","content":[part]}),
        json!({"type":"message","role":"user","content":[part]}),
        json!({"type":"function_call_output","call_id":"f","output":[part]}),
        json!({"type":"custom_tool_call_output","call_id":"c","output":[part]}),
        json!({"type":"computer_call_output","call_id":"s","output":{
            "type":"computer_screenshot","image_url":"https://example.invalid/screen.png"
        }}),
    ] {
        let body = json!({"input":[item]});
        assert!(
            request_facts("openai", body.as_object().unwrap()).vision,
            "{body}"
        );
    }
    let body = json!({"input":[
        {"type":"additional_tools","tools":[{"type":"function","name":"lookup",
            "parameters":{"type":"object","examples":[part]}}]},
        {"role":"user","content":[{"type":"input_text","text":"hello","metadata":part}]},
        {"type":"tool_search_call","arguments":{"content":[part]}},
        {"type":"future_item","content":[part]}
    ]});
    assert!(!request_facts("openai", body.as_object().unwrap()).vision);
}

#[test]
fn messages_vision_uses_content_blocks_and_document_sources() {
    let image =
        json!({"type":"image","source":{"type":"url","url":"https://example.invalid/image.png"}});
    let document = json!({"type":"document","source":{"type":"content","content":[image]}});
    for block in [
        image.clone(),
        document.clone(),
        json!({"type":"tool_result","tool_use_id":"t","content":[document]}),
        json!({"type":"web_fetch_tool_result","tool_use_id":"t","content":{
            "type":"web_fetch_result","url":"https://example.invalid","content":document
        }}),
    ] {
        let body = json!({"messages":[{"role":"user","content":[block]}]});
        assert!(
            request_facts("anthropic", body.as_object().unwrap()).vision,
            "{body}"
        );
    }
    let body = json!({"messages":[{"role":"assistant","content":[
        {"type":"tool_use","id":"t","name":"lookup","input":{"content":[image]}},
        {"type":"future_block","content":[image]},
        {"type":"text","text":"hello","metadata":image}
    ]}]});
    assert!(!request_facts("anthropic", body.as_object().unwrap()).vision);
}

#[test]
fn responses_image_input_and_generation_are_independent_of_item_order() {
    let vision = json!({"role":"user","content":[{"type":"input_image","image_url":"https://example.invalid/image.png"}]});
    let tools = json!({"type":"additional_tools","tools":[{"type":"image_generation"}]});
    for input in [[&vision, &tools], [&tools, &vision]] {
        let body = json!({"input": input});
        let facts = request_facts("openai", body.as_object().unwrap());
        assert!(facts.vision && facts.image_generation, "{body}");
    }
}

#[test]
fn image_generation_detection_distinguishes_tools_from_image_inputs_and_passive_namespaces() {
    for body in [
        json!({"tools":[{"type":"image_generation"}]}),
        json!({"tool_choice":{"type":"image_generation"}}),
        json!({"tool_choice":{"type":"allowed_tools","tools":[{"type":"image_generation"}]}}),
        json!({"input":[{"type":"additional_tools","tools":[{"type":"image_generation"}]}]}),
    ] {
        assert!(
            request_facts("openai", body.as_object().expect("请求正文")).image_generation,
            "{body}"
        );
    }
    for body in [
        json!({"input":"Please generate an image"}),
        json!({"input":[{"role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,AA=="}]}]}),
        json!({"tools":[{"type":"namespace","name":"image_gen","tools":[{"type":"function","name":"imagegen"}]}]}),
        json!({"tools":[{"type":"function","name":"image_generation"}]}),
    ] {
        assert!(
            !request_facts("openai", body.as_object().expect("请求正文")).image_generation,
            "{body}"
        );
    }
    let body = json!({"tools":[{"type":"image_generation"}]});
    for protocol in ["anthropic", "private"] {
        assert!(!request_facts(protocol, body.as_object().expect("请求正文")).image_generation);
    }
}

#[test]
fn messages_request_observation_preserves_explicit_effort_without_inventing_defaults() {
    for (options, expected) in [
        (json!({"output_config":{"effort":"xhigh"}}), Some("xhigh")),
        (
            json!({"thinking":{"type":"adaptive"},"output_config":{"effort":"low"}}),
            Some("low"),
        ),
        (
            json!({"thinking":{"type":"disabled"},"output_config":{"effort":"high"}}),
            Some("high"),
        ),
        (
            json!({"output_config":{"effort":" Future-Level "}}),
            Some("Future-Level"),
        ),
        (json!({"output_config":{"effort":" "}}), None),
        (json!({"output_config":{"effort":null}}), None),
        (json!({"output_config":{"effort":42}}), None),
        (json!({"thinking":{"type":"adaptive"}}), None),
        (
            json!({"thinking":{"type":"enabled","budget_tokens":32768}}),
            None,
        ),
        (json!({}), None),
    ] {
        let mut body = json!({"model":"gpt-5.4","max_tokens":128,"messages":[{"role":"user","content":"hello"}]});
        body.as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        let observation = request_observation(
            "anthropic",
            body.as_object().unwrap(),
            &Map::new(),
            Some("inapplicable-previous-effort"),
        );
        assert_eq!(
            observation.reasoning_effort.as_deref(),
            expected,
            "{options}"
        );
    }
}

#[test]
fn genai_native_fields_preserve_tool_arguments_and_separate_vision_from_image_generation() {
    let body = json!({
        "tools": [{"functionDeclarations": [{"name": "lookup"}]}],
        "contents": [{"role": "user", "parts": [{
            "functionResponse": {
                "parts": [{"inlineData": {"mimeType": "image/png", "data": "AA=="}}],
                "response": {"responseFormat": [{"image": {}}]}
            }
        }]}],
        "generationConfig": {
            "maxOutputTokens": 128,
            "responseFormat": [{"text":{"schema":{"type":"object"}}}],
            "thinkingConfig": {"thinkingLevel":"HIGH"}
        }
    });
    let body = body.as_object().expect("请求正文");
    let facts = request_facts("genai", body);
    assert_eq!(facts.max_output_tokens, Some(128));
    assert!(facts.tools && facts.vision && facts.reasoning && facts.json_schema);
    assert!(!facts.image_generation && !facts.native_continuation);
    assert_eq!(
        request_observation("genai", body, &Map::new(), None)
            .reasoning_effort
            .as_deref(),
        Some("high")
    );

    for config in [
        json!({"response_modalities": ["TEXT", "IMAGE"]}),
        json!({"responseModalities": [2]}),
        json!({"response_format":[{"image":{}}]}),
        json!({"image_config":{}}),
    ] {
        let body = json!({"generation_config": config});
        assert!(request_facts("genai", body.as_object().expect("请求正文")).image_generation);
    }
}
