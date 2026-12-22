//! Chat 原文解析与选路事实不依赖任何目标转换

use gateway_protocol::{
    chat_completions::{CHAT_PROTOCOL, ChatError, genai, messages, parse_request, responses},
    request::{request_facts, request_observation},
};
use serde_json::{Map, Value, json};

fn target_requests(body: &Map<String, Value>) -> [Result<Map<String, Value>, ChatError>; 3] {
    [
        responses::convert_request(body),
        messages::convert_request(body, &Default::default()),
        genai::convert_request(body),
    ]
}

#[test]
fn parsing_retains_original_protocol_and_usage_preference() {
    let value = json!({"model":"m","messages":[{"role":"user","content":"hello"}],"stream":true,"stream_options":{"include_usage":true},"future":{"store":true}});
    let parsed = parse_request(&serde_json::to_vec(&value).unwrap()).unwrap();
    assert_eq!(parsed, value.as_object().unwrap().clone());
    assert!(!parsed.contains_key("input"));
}

#[test]
fn serialized_inline_tool_images_match_typed_parts_in_routing_and_conversion() {
    let request = |content: Value| {
        json!({"model":"m","messages":[
            {"role":"assistant","tool_calls":[{"type":"function","id":"call_a","function":{"name":"capture","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"call_a","content":content}
        ]})
    };
    let url = "data:image/png;base64,AA==";
    for image in [
        json!({"type":"image_url","image_url":{"url":url,"detail":"high"}}),
        json!({"type":"input_image","image_url":url,"detail":"original"}),
    ] {
        let parts = json!([{"type":"text","text":"capture"},image]);
        let encoded = request(parts.to_string().into());
        let typed = request(parts);
        let body = encoded.as_object().unwrap();
        assert!(request_facts(CHAT_PROTOCOL, body).vision);
        for (actual, expected) in target_requests(body)
            .into_iter()
            .zip(target_requests(typed.as_object().unwrap()))
        {
            assert_eq!(actual.unwrap(), expected.unwrap());
        }
    }
    for text in [
        "[broken",
        r#"[{"type":"text","text":"example"}]"#,
        r#"[{"type":"input_image","image_url":"https://example.com/img.png"}]"#,
        r#"[{"type":"input_image","image_url":"data:image/png;base64,AA==","status":"example"}]"#,
        r#"[{"type":"input_image","image_url":"data:image/png;base64,AA=="},{"type":"other"}]"#,
    ] {
        let encoded = request(text.into());
        let body = encoded.as_object().unwrap();
        assert!(!request_facts(CHAT_PROTOCOL, body).vision);
        assert_eq!(
            responses::convert_request(body).unwrap()["input"][1]["output"],
            text
        );
    }
}

#[test]
fn facts_are_extracted_from_chat_fields_directly() {
    let value = json!({"model":"m","max_tokens":12,"max_completion_tokens":34,"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]}],"tools":[{"type":"function","function":{"name":"f"}}],"reasoning_effort":"high","response_format":{"type":"json_schema"}});
    let facts = request_facts(CHAT_PROTOCOL, value.as_object().unwrap());
    assert_eq!(facts.max_output_tokens, Some(34));
    assert!(facts.vision && facts.tools && facts.reasoning && facts.json_schema);
    assert!(!facts.native_continuation);
    assert_eq!(
        request_observation(
            CHAT_PROTOCOL,
            value.as_object().unwrap(),
            &Default::default(),
            None
        )
        .reasoning_effort
        .as_deref(),
        Some("high")
    );
}

#[test]
fn invalid_envelopes_and_chat_controls_keep_safe_field_errors() {
    assert_eq!(parse_request(b"[").err(), Some(ChatError::MalformedJson));
    assert_eq!(parse_request(b"[]").err(), Some(ChatError::ExpectedObject));
    for (field, value) in [
        ("n", json!(2)),
        ("store", json!(true)),
        ("previous_response_id", json!("resp_previous")),
        ("stream_options", json!(true)),
    ] {
        let mut request = super::request();
        request.insert(field.into(), value);
        let error = parse_request(&serde_json::to_vec(&request).unwrap())
            .err()
            .unwrap();
        assert_eq!(error.parameter(), Some(field));
    }
}

#[test]
fn invalid_tool_history_reports_source_path() {
    for (identity, parameter) in [
        (json!({"name":" "}), "messages[0].name"),
        (json!({"name":17}), "messages[0].name"),
        (
            json!({"name":"notifications","tool_call_id":""}),
            "messages[0].tool_call_id",
        ),
        (
            json!({"name":"notifications","tool_call_id":17}),
            "messages[0].tool_call_id",
        ),
    ] {
        let mut message = json!({"role":"tool","content":"ok"});
        message
            .as_object_mut()
            .unwrap()
            .extend(identity.as_object().unwrap().clone());
        let request = json!({"model":"m","messages":[message]});
        let error = parse_request(&serde_json::to_vec(&request).unwrap()).unwrap_err();
        assert_eq!(error.parameter(), Some(parameter));
    }
}

#[test]
fn idless_tool_outputs_preserve_the_original_request_and_target_requirements() {
    for notice in [
        json!({"role":"tool","name":"notifications","namespace":"agent","content":"notice"}),
        json!({"role":"tool","content":"notice"}),
    ] {
        let request = json!({"model":"m","messages":[{"role":"user","content":"hello"},notice]});
        let parsed = parse_request(&serde_json::to_vec(&request).unwrap()).unwrap();
        assert_eq!(&parsed, request.as_object().unwrap());
        assert!(responses::convert_request(&parsed).is_ok());
        for result in [
            messages::convert_request(&parsed, &Default::default()),
            genai::convert_request(&parsed),
        ] {
            assert_eq!(
                result.unwrap_err().parameter(),
                Some("messages[1].tool_call_id")
            );
        }
    }
}

#[test]
fn unsupported_content_is_rejected_before_any_target_is_selected() {
    for (role, part) in [
        ("user", json!({"type":"SENSITIVE_CONTENT"})),
        (
            "assistant",
            json!({"type":"image_url","image_url":{"url":"https://example.invalid/private"}}),
        ),
    ] {
        let request = json!({"model":"m","messages":[{"role":role,"content":[part]}]});
        let error = parse_request(&serde_json::to_vec(&request).unwrap())
            .err()
            .unwrap();
        assert_eq!(error.parameter(), Some("messages[0].content[0].type"));
        assert!(!error.to_string().contains("SENSITIVE_CONTENT"));
    }
}

#[test]
fn capability_facts_only_read_protocol_declarations() {
    let mut body = super::request();
    body.insert("tools".into(), json!([{"type":"function","function":{"name":"save","parameters":{"type":"object","properties":{"payload":{"type":"object","default":{"type":"image_generation"}}},"examples":[{"type":"image_generation"}]}}}]));
    body.insert(
        "messages".into(),
        json!([{"role":"user","content":"hello","metadata":{"type":"image_url"}}]),
    );
    let facts = request_facts(CHAT_PROTOCOL, &body);
    assert!(!facts.image_generation && !facts.vision);
    assert!(facts.tools);
    body["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"image_generation"}));
    assert!(request_facts(CHAT_PROTOCOL, &body).image_generation);
    body.remove("tools");
    body.insert("web_search_options".into(), json!(null));
    assert!(!request_facts(CHAT_PROTOCOL, &body).tools);
}

#[test]
fn empty_history_is_omitted_only_when_converting() {
    let mut baseline = super::request();
    baseline["messages"] = json!([
        {"role":"developer","content":"Keep replies short."},
        {"role":"user","content":"hello"}
    ]);
    let expected = target_requests(&baseline).map(Result::unwrap);
    for role in ["system", "developer", "assistant"] {
        for content in [
            None,
            Some(Value::Null),
            Some(json!("")),
            Some(json!([])),
            Some(json!([{"type":"text","text":""},{"type":"output_text","text":""}])),
            Some(json!([{"type":"input_text","text":null}])),
            Some(json!([{"type":"text","text":"","prompt_cache_breakpoint":null}])),
        ] {
            let mut placeholder =
                json!({"role":role,"tool_calls":[],"refusal":"","tool_call_id":""});
            if let Some(content) = content {
                placeholder["content"] = content;
            }
            let mut body = baseline.clone();
            body["messages"]
                .as_array_mut()
                .unwrap()
                .insert(1, placeholder.clone());
            let parsed = parse_request(&serde_json::to_vec(&body).unwrap()).unwrap();
            assert_eq!(parsed, body);
            assert_eq!(target_requests(&parsed).map(Result::unwrap), expected);

            body["messages"] = json!([placeholder]);
            for error in target_requests(&body).map(Result::unwrap_err) {
                assert_eq!(error.parameter(), Some("messages"));
            }
        }
    }
}

#[test]
fn empty_history_fields_preserve_tool_calls_results_and_refusals() {
    let mut body = super::request();
    body["messages"] = json!([
        {"role":"user","content":"hello"},
        {"role":"assistant","tool_calls":[{"id":"c","type":"function","function":{"name":"f","arguments":"{}"}}]},
        {"role":"tool","tool_call_id":"c","content":""},
        {"role":"assistant","refusal":"declined"}
    ]);
    let expected = target_requests(&body).map(Result::unwrap);
    assert_eq!(expected[0]["input"][1]["call_id"], "c");
    assert_eq!(expected[0]["input"][2]["output"], "");
    assert_eq!(expected[1]["messages"][1]["content"][0]["type"], "tool_use");
    assert_eq!(expected[1]["messages"][3]["content"][0]["text"], "declined");
    assert_eq!(
        expected[2]["contents"][2]["parts"][0]["functionResponse"]["id"],
        "c"
    );
    assert_eq!(expected[2]["contents"][3]["parts"][0]["text"], "declined");
    body["messages"][0] = json!({"role":"user","content":"hello","name":17,"refusal":"","tool_calls":[],"tool_call_id":""});
    for content in [
        Value::Null,
        json!(""),
        json!([]),
        json!([{"type":"text","text":""}]),
        json!([{"type":"output_text","text":null}]),
    ] {
        body["messages"][1]["content"] = content.clone();
        body["messages"][3]["content"] = content;
        assert_eq!(target_requests(&body).map(Result::unwrap), expected);
    }
    body["messages"][2]["content"] =
        json!([{"type":"text","text":""},{"type":"text","text":"x"},{"type":"text","text":""}]);
    let [responses, messages, genai] = target_requests(&body).map(Result::unwrap);
    assert_eq!(responses["input"][2]["output"].as_array().unwrap().len(), 3);
    assert_eq!(
        messages["messages"][2]["content"][0]["content"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        genai["contents"][2]["parts"][0]["functionResponse"]["response"]["output"],
        "\nx\n"
    );
    body["messages"][2]["content"][0]["text"] = Value::Null;
    assert_eq!(
        target_requests(&body).map(Result::unwrap),
        [responses, messages, genai]
    );
    body["messages"][2]["content"] = json!("");
    body["messages"][2]["name"] = json!(17);
    let parsed = parse_request(&serde_json::to_vec(&body).unwrap()).unwrap();
    let [responses, messages, genai] = target_requests(&parsed);
    assert_eq!(responses.unwrap_err().parameter(), Some("messages[2].name"));
    assert_eq!(messages.unwrap(), expected[1]);
    assert_eq!(genai.unwrap(), expected[2]);
}

#[test]
fn filters_only_plain_empty_history_parts_and_keeps_source_indices() {
    let mut body = super::request();
    let blank = json!({"type":"input_text","text":""});
    let space = json!({"type":"text","text":" "});
    for role in ["system", "developer", "assistant", "user"] {
        body["messages"] = json!([{"role":role,"content":[space]}, {"role":"user","content":"hi"}]);
        let expected = target_requests(&body).map(Result::unwrap);
        body["messages"][0]["content"] = json!([blank, space, blank]);
        let actual = target_requests(&body).map(Result::unwrap);
        body["messages"][0]["content"][0]["text"] = Value::Null;
        assert_eq!(target_requests(&body).map(Result::unwrap), actual);
        if role == "user" {
            assert_eq!(
                actual[0]["input"][0]["content"].as_array().unwrap().len(),
                3
            );
            assert_eq!(actual[1]["messages"][0]["content"][1]["text"], " ");
            assert_eq!(actual[2]["contents"][0]["parts"][1]["text"], " ");
        } else {
            assert_eq!(actual, expected);
        }
    }
    let marked = json!({"type":"text","text":null,"prompt_cache_breakpoint":{"mode":"explicit"}});
    body["messages"][0] = json!({"role":"developer","content":[blank,marked]});
    let converted = responses::convert_request(&body).unwrap();
    assert_eq!(
        converted["input"][0]["content"],
        json!([{"type":"input_text","text":"","prompt_cache_breakpoint":{"mode":"explicit"}}])
    );
    body["messages"][0]["role"] = json!("assistant");
    assert_eq!(
        responses::convert_request(&body).unwrap_err().parameter(),
        Some("messages[0].content[1].prompt_cache_breakpoint")
    );
    for (part, code) in [
        (json!({"type":"text"}), "missing_required_parameter"),
        (json!({"type":"text","text":17}), "invalid_type"),
        (json!({"type":"text","text":{}}), "invalid_type"),
    ] {
        body["messages"][0]["content"] = json!([{"type":"text","text":null},part]);
        for error in target_requests(&body).map(Result::unwrap_err) {
            assert_eq!(error.parameter(), Some("messages[0].content[1].text"));
            assert_eq!(error.code(), code);
        }
    }
}

#[test]
fn null_chat_controls_fall_back_to_native_format_and_effort() {
    let mut body = super::request();
    let schema = json!({"type":"object","properties":{"q":{"type":"string"}}});
    body.insert(
        "text".into(),
        json!({"format":{"type":"json_schema","name":"answer","schema":schema}}),
    );
    body.insert("reasoning".into(), json!({"effort":"low"}));
    let expected = target_requests(&body).map(Result::unwrap);
    assert_eq!(expected[1]["output_config"]["format"]["schema"], schema);
    assert_eq!(
        expected[2]["generationConfig"]["responseJsonSchema"],
        schema
    );
    assert_eq!(expected[1]["thinking"]["budget_tokens"], 1024);
    assert_eq!(
        expected[2]["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        1024
    );
    body.insert("response_format".into(), Value::Null);
    body.insert("reasoning_effort".into(), Value::Null);
    assert_eq!(target_requests(&body).map(Result::unwrap), expected);
    assert!(request_facts(CHAT_PROTOCOL, &body).json_schema);

    body["response_format"] = json!({"type":"text"});
    body["reasoning_effort"] = json!("none");
    let [responses, messages, genai] = target_requests(&body).map(Result::unwrap);
    assert!(!request_facts(CHAT_PROTOCOL, &body).json_schema);
    assert_eq!(responses["text"]["format"]["type"], "text");
    assert!(messages.get("output_config").is_none());
    assert!(
        genai["generationConfig"]
            .get("responseJsonSchema")
            .is_none()
    );
    assert_eq!(messages["thinking"]["type"], "disabled");
    assert_eq!(
        genai["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        0
    );
    body["reasoning_effort"] = json!(5);
    for error in target_requests(&body).map(Result::unwrap_err) {
        assert_eq!(error.parameter(), Some("reasoning_effort"));
    }
}

#[test]
fn null_function_parameters_follow_each_targets_default() {
    let mut body = super::request();
    body.insert(
        "tools".into(),
        json!([{"type":"function","function":{"name":"clock"}}]),
    );
    let expected = target_requests(&body).map(Result::unwrap);
    assert!(expected[0]["tools"][0].get("parameters").is_none());
    let default_schema = json!({"type":"object","properties":{}});
    assert_eq!(expected[1]["tools"][0]["input_schema"], default_schema);
    assert_eq!(
        expected[2]["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"],
        default_schema
    );
    body["tools"][0]["function"] =
        json!({"name":"clock","parameters":null,"description":null,"strict":null});
    assert_eq!(target_requests(&body).map(Result::unwrap), expected);

    let schema =
        json!({"type":"object","properties":{"q":{"type":["string","null"],"default":null}}});
    body["tools"][0]["function"]["parameters"] = schema.clone();
    let [responses, messages, genai] = target_requests(&body).map(Result::unwrap);
    assert_eq!(responses["tools"][0]["parameters"], schema);
    assert_eq!(messages["tools"][0]["input_schema"], schema);
    assert_eq!(
        genai["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"],
        schema
    );
}

#[test]
fn stop_sequences_are_mapped_only_for_targets_that_support_them() {
    let mut body = super::request();
    let baseline = target_requests(&body).map(Result::unwrap);
    for stop in [Value::Null, json!([])] {
        body.insert("stop".into(), stop);
        assert_eq!(target_requests(&body).map(Result::unwrap), baseline);
    }
    for (stop, expected) in [
        (json!(" END"), json!([" END"])),
        (json!([" END", "\n"]), json!([" END", "\n"])),
    ] {
        body["stop"] = stop;
        let [responses, messages, genai] = target_requests(&body).map(Result::unwrap);
        assert_eq!(responses, baseline[0]);
        assert_eq!(messages["stop_sequences"], expected);
        assert_eq!(genai["generationConfig"]["stopSequences"], expected);
    }
    for (stop, param) in [(json!(5), "stop"), (json!(["end", null]), "stop[1]")] {
        body["stop"] = stop;
        let [responses, messages, genai] = target_requests(&body);
        assert_eq!(responses.unwrap(), baseline[0]);
        for result in [messages, genai] {
            assert_eq!(result.unwrap_err().parameter(), Some(param));
        }
    }
}

#[test]
fn stream_options_affect_only_streaming_delivery() {
    for stream in [None, Some(false), Some(true)] {
        let mut body = super::request();
        if let Some(stream) = stream {
            body.insert("stream".into(), json!(stream));
        }
        let expected = target_requests(&body).map(Result::unwrap);
        body.insert(
            "stream_options".into(),
            json!({"include_usage":true, "include_obfuscation":false}),
        );
        assert_eq!(target_requests(&body).map(Result::unwrap), expected);
        body["stream_options"]["include_obfuscation"] = json!(true);
        if stream == Some(true) {
            for error in target_requests(&body).map(Result::unwrap_err) {
                assert_eq!(
                    error.parameter(),
                    Some("stream_options.include_obfuscation")
                );
            }
        } else {
            assert_eq!(target_requests(&body).map(Result::unwrap), expected);
        }
    }
}

#[test]
fn all_targets_apply_the_same_common_request_validation() {
    for (field, value, parameter) in [
        (
            "messages",
            json!([{"role":"system","content":null},{"role":"developer","content":null}]),
            "messages",
        ),
        (
            "messages",
            json!([{"role":"developer"},{"role":"assistant","audio":{"id":"audio"}}]),
            "messages[1].audio",
        ),
        (
            "messages",
            json!([{"role":"system","content":42}]),
            "messages[0].content",
        ),
        (
            "messages",
            json!([{"role":"system","content":null},{"role":"user","content":null}]),
            "messages[1].content",
        ),
        (
            "messages",
            json!([{"role":"tool","tool_call_id":"c","content":null}]),
            "messages[0].content",
        ),
        (
            "messages",
            json!([{"role":"system","content":null,"tool_calls":[{}]}]),
            "messages[0].tool_calls",
        ),
        (
            "messages",
            json!([{"role":"assistant","content":"ok","refusal":17}]),
            "messages[0].refusal",
        ),
        (
            "messages",
            json!([{"role":"assistant","tool_calls":{}}]),
            "messages[0].tool_calls",
        ),
        (
            "messages",
            json!([{"role":"developer","tool_call_id":"c"}]),
            "messages[0].tool_call_id",
        ),
        (
            "messages",
            json!([{"role":"user","content":"ok","refusal":"declined"}]),
            "messages[0].refusal",
        ),
        (
            "messages",
            json!([{"role":"assistant","tool_calls":[{"id":"c","type":"function","function":{"name":"f","arguments":17}}]}]),
            "messages[0].tool_calls[0].function.arguments",
        ),
        ("n", json!(2), "n"),
        (
            "stream_options",
            json!({"include_usage":1}),
            "stream_options.include_usage",
        ),
    ] {
        let mut body = super::request();
        body.insert(field.into(), value);
        let expected = parse_request(&serde_json::to_vec(&body).unwrap())
            .err()
            .unwrap();
        assert_eq!(expected.parameter(), Some(parameter));
        for result in target_requests(&body) {
            assert_eq!(result.unwrap_err(), expected);
        }
    }
}

#[test]
fn custom_format_constraints_are_preserved_or_rejected_by_the_target() {
    for (format, expected) in [
        (json!(null), json!(null)),
        (json!({"type":"text"}), json!({"type":"text"})),
        (
            json!({"type":"grammar","grammar":{"syntax":"lark","definition":"PRIVATE_GRAMMAR"}}),
            json!({"type":"grammar","syntax":"lark","definition":"PRIVATE_GRAMMAR"}),
        ),
        (json!(17), json!(17)),
    ] {
        let mut body = super::request();
        body.insert(
            "tools".into(),
            json!([{"type":"custom","custom":{"name":"run","format":format}}]),
        );
        let responses = responses::convert_request(&body).unwrap();
        assert_eq!(responses["tools"][0]["format"], expected);
        for result in [
            messages::convert_request(&body, &Default::default()),
            genai::convert_request(&body),
        ] {
            if format.is_null() || format["type"] == "text" {
                assert!(result.is_ok());
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.parameter(), Some("tools[0].custom.format"));
                assert!(!error.to_string().contains("PRIVATE_GRAMMAR"));
            }
        }
    }
}
