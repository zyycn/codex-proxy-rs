//! SIWC 在两种传输下保留用户消息、开发者指令和工具历史

#[path = "../../src/transport/siwc.rs"]
mod wire;

use gateway_protocol::openai::codex::reasoning_effort_override;
use serde_json::{Value, json};

fn prepare(request: &mut Value, previous: Option<&Value>) -> Option<Value> {
    let body = request.as_object_mut().unwrap();
    let update = reasoning_effort_override(body, previous).cloned();
    wire::prepare(body, update.as_ref());
    update
}

#[test]
fn siwc_applies_the_latest_effort_and_only_inherits_it_on_continuation() {
    let mut first = json!({
        "reasoning":{"effort":"low","summary":"auto","context":"all_turns"},
        "input":[
            {"type":"configuration_update","reasoning":{"effort":"medium"}},
            {"type":"message","role":"user","content":"hello"},
            {"type":"configuration_update","reasoning":{"effort":"high"}},
            {"type":"custom_tool_call_output","call_id":"call","output":"done"}
        ]
    });
    let update = prepare(&mut first, None);
    assert_eq!(
        first["reasoning"],
        json!({"effort":"high","summary":"auto","context":"all_turns"})
    );
    assert_eq!(
        first["input"],
        json!([
            {"type":"message","role":"user","content":"hello"},
            {"type":"custom_tool_call_output","call_id":"call","output":"done"}
        ])
    );

    for (previous, expected) in [(Some("resp_1"), "high"), (None, "low")] {
        let mut next = json!({
            "previous_response_id":previous,"reasoning":{"effort":"low"},
            "input":[{"type":"message","role":"user","content":"next"}]
        });
        prepare(&mut next, update.as_ref());
        assert_eq!(next["reasoning"]["effort"], expected);
    }
}

#[test]
fn siwc_preserves_effort_types_and_clears_empty_updates() {
    for effort in [json!("xhigh"), json!(64), Value::Null] {
        let mut request = json!({"previous_response_id":"resp_1","input":[
            {"type":"configuration_update","reasoning":{"effort":"medium"}},
            {"type":"configuration_update","reasoning":{"effort":effort}},
            {"type":"message","role":"user","content":"configuration_update"}
        ]});
        prepare(&mut request, Some(&json!("high")));
        assert_eq!(
            request["input"],
            json!([{"type":"message","role":"user","content":"configuration_update"}])
        );
        if effort.is_null() {
            assert!(request.get("reasoning").is_none());
        } else {
            assert_eq!(request["reasoning"], json!({"effort":effort}));
        }
    }
}

#[test]
fn siwc_preserves_ws_continuation_and_output_limit_without_codex_metadata() {
    let mut body = json!({
        "previous_response_id":"resp_id", "client_metadata":{"session":"private"},
        "store":true, "max_output_tokens":16, "metadata":{"key":"value"},
        "input":[{"role":"system","content":"Guide"},{"type":"function_call_output","call_id":"call","output":"ok"}],
    });
    let input = body["input"].clone();
    prepare(&mut body, None);
    assert_eq!(
        body,
        json!({"previous_response_id":"resp_id","store":false,"max_output_tokens":16,"input":input})
    );
    assert!(wire::validate(body.as_object().unwrap()).is_ok());
}

#[test]
fn siwc_only_resumes_output_limit_with_an_id() {
    for (kind, reason, id, expected) in [
        (
            "response.incomplete",
            "max_output_tokens",
            "resp_limit",
            Some("resp_limit"),
        ),
        ("response.incomplete", "max_output_tokens", "", None),
        (
            "response.incomplete",
            "content_filter",
            "resp_filtered",
            None,
        ),
        ("response.incomplete", "unknown", "resp_unknown", None),
        ("response.failed", "max_output_tokens", "resp_failure", None),
    ] {
        let event =
            json!({"type":kind,"response":{"id":id,"incomplete_details":{"reason":reason}}});
        assert_eq!(wire::output_limit_id(&event), expected);
    }
}
