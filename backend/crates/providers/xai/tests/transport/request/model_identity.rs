//! 验证路由模型标识与业务参数在 xAI 请求编码后保持原值

use super::*;

#[test]
fn routed_model_and_business_parameters_are_preserved() {
    let fields = json!({
        "presence_penalty": 0.1,
        "frequency_penalty": 0.2,
        "stop": ["done"],
        "logprobs": true,
        "top_logprobs": 5
    });
    let mut body = fields.clone();
    body["model"] = json!("client-model");
    body["input"] = json!("hello");
    let request = raw_request(body);

    for model in [
        "grok-4.7",
        "grok-latest",
        "grok-4.20-reasoning",
        "Grok-4.7",
        "xai/grok-4.7",
        "tenant/custom-model",
    ] {
        let encoded = GrokResponsesRequest::encode(&request, model, &client_key())
            .expect("routed upstream model");
        assert_eq!(encoded.body()["model"], model);
        for (key, value) in fields.as_object().expect("fields") {
            assert_eq!(encoded.body().get(key), Some(value), "{model} {key}");
        }
    }
}

#[test]
fn explicit_cache_key_precedes_grok_session_headers() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let body = json!({"model":"grok-4.7","input":"hello","prompt_cache_key":"body-session"});
    let expected =
        GrokResponsesRequest::encode(&raw_request(body.clone()), "grok-4.7", &client_key())
            .unwrap();
    let request = GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai",body.as_object().unwrap().clone()).unwrap()
            .with_context(json!({"opaque_request_headers":[["x-grok-session-id",STANDARD.encode(b"header-session")]]}).as_object().unwrap().clone()),
    );
    let actual = GrokResponsesRequest::encode(&request, "grok-4.7", &client_key()).unwrap();
    assert_eq!(actual.session_id(), expected.session_id());
}
