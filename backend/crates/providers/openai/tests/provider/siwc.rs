//! SIWC 只使用完整输入，保留用户消息、开发者指令和工具历史

#[path = "../../src/provider/siwc.rs"]
mod wire;

use serde_json::json;

#[test]
fn siwc_http_normalizes_inputs_and_preserves_tool_history() {
    let mut body = json!({"input":"Hello","store":true,"temperature":0.2,"max_output_tokens":200,"metadata":{"a":"b"}});
    wire::prepare(body.as_object_mut().unwrap()).unwrap();
    assert_eq!(
        body,
        json!({"input":[{"role":"user","content":"Hello"}],"store":false})
    );
    body["input"] = json!([{"type":"message","role":"system","content":"Guide"},{"type":"function_call_output","call_id":"call","output":"ok"},{"type":"message","role":"assistant","content":"Answer"}]);
    wire::prepare(body.as_object_mut().unwrap()).unwrap();
    assert_eq!(
        body["input"][0],
        json!({"role":"developer","content":"Guide"})
    );
    assert_eq!(body["input"][1]["type"], "function_call_output");
    assert_eq!(body["input"][2]["type"], "message");
    body["previous_response_id"] = json!("resp_id");
    assert!(wire::prepare(body.as_object_mut().unwrap()).is_err());
}
