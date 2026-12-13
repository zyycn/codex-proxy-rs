//! SIWC 在两种传输下保留用户消息、开发者指令和工具历史

#[path = "../../src/transport/siwc.rs"]
mod wire;

use serde_json::json;

#[test]
fn siwc_preserves_ws_continuation_and_output_limit_without_codex_metadata() {
    let mut body = json!({
        "previous_response_id":"resp_id", "client_metadata":{"session":"private"},
        "store":true, "max_output_tokens":16, "metadata":{"key":"value"},
        "input":[{"role":"system","content":"Guide"},{"type":"function_call_output","call_id":"call","output":"ok"}],
    });
    let input = body["input"].clone();
    wire::prepare(body.as_object_mut().unwrap());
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
