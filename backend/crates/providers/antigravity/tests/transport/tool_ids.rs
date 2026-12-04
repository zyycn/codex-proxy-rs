//! 原生 Claude 工具 ID 配对、透明保留及生成模式边界

use crate::{
    profile,
    transport::{CloudCodeClient, GenerateMode},
};
use serde_json::{Value, json, value::RawValue};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

async fn client() -> (MockServer, CloudCodeClient) {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{}})))
        .mount(&server)
        .await;
    Mock::given(path("/v1internal:streamGenerateContent"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("data: {\"response\":{}}\n\n", "text/event-stream"),
        )
        .mount(&server)
        .await;
    Mock::given(path("/v1internal:countTokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"totalTokens":42})))
        .mount(&server)
        .await;
    let client = CloudCodeClient::new(
        &server.uri().parse().unwrap(),
        None,
        &profile::Selection::default().resolve("2.34.0", None),
    )
    .unwrap();
    (server, client)
}

async fn generate(
    server: &MockServer,
    client: &CloudCodeClient,
    body: &str,
    model: &str,
    mode: GenerateMode,
) -> Box<RawValue> {
    client
        .generate("project", model, "token", body.as_bytes(), mode, &[])
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    let envelope: std::collections::BTreeMap<String, Box<RawValue>> =
        serde_json::from_slice(&requests.last().unwrap().body).unwrap();
    envelope["request"].clone()
}

fn call(name: &str, id: Option<&str>) -> Value {
    let mut call = json!({"name":name,"args":{}});
    if let Some(id) = id {
        call["id"] = id.into();
    }
    json!({"functionCall":call})
}

fn response(name: &str, id: Option<&str>) -> Value {
    let mut response = json!({"name":name,"response":{"output":"ok"}});
    if let Some(id) = id {
        response["id"] = id.into();
    }
    json!({"functionResponse":response})
}

fn history(calls: Vec<Value>, responses: Vec<Value>) -> Value {
    json!({"contents":[{"role":"model","parts":calls},{"role":"user","parts":responses}]})
}

#[tokio::test]
async fn missing_ids_pair_by_name_and_parallel_order_without_reencoding_business_fields() {
    let (server, client) = client().await;
    let contents = r#"[{"role":"model","parts":[{"thought":true,"text":"reason","thoughtSignature":"opaque=="},{"functionCall":{"name":"look\u0075p","args":{"large":98765432109876543210987654,"n":1e+09,"n":2}}},{"function_call":{"name":"read","args":{}}},{"text":"next"},{"functionCall":{"name":"lookup","args":{"key":"third"}}}]},{"role":"user","parts":[{"function_response":{"name":"read","response":{"output":"second"}}},{"functionResponse":{"name":"lookup","response":{"output":"first","functionCall":{"name":"nested"}}}},{"text":"next"},{"function_response":{"name":"lookup","response":{"output":"third"}}}]}]"#;
    let body = format!(r#"{{"contents":{contents},"unknown":1e+09,"unknown":2}}"#);
    for mode in [GenerateMode::Json, GenerateMode::Stream] {
        let outgoing = generate(&server, &client, &body, "claude-opus-5-5-medium", mode).await;
        let value: Value = serde_json::from_str(outgoing.get()).unwrap();
        let first = value["contents"][0]["parts"][1]["functionCall"]["id"]
            .as_str()
            .unwrap();
        let second = value["contents"][0]["parts"][2]["function_call"]["id"]
            .as_str()
            .unwrap();
        let third = value["contents"][0]["parts"][4]["functionCall"]["id"]
            .as_str()
            .unwrap();
        assert!(!first.is_empty());
        assert_ne!(first, second);
        assert_ne!(first, third);
        assert_ne!(second, third);
        assert_eq!(
            value["contents"][1]["parts"][3]["function_response"]["id"],
            third
        );
        assert_eq!(
            value["contents"][1]["parts"][1]["functionResponse"]["id"],
            first
        );
        assert_eq!(
            value["contents"][1]["parts"][0]["function_response"]["id"],
            second
        );
        let restored = outgoing
            .get()
            .replace(&format!(",\"id\":\"{first}\""), "")
            .replace(&format!(",\"id\":\"{second}\""), "")
            .replace(&format!(",\"id\":\"{third}\""), "");
        assert!(restored.contains(contents));
        assert!(restored.contains(r#""unknown":1e+09,"unknown":2"#));
        assert!(
            value["contents"][1]["parts"][1]["functionResponse"]["response"]["functionCall"]
                .get("id")
                .is_none()
        );
    }
}

#[tokio::test]
async fn existing_ids_are_reused_and_generated_ids_survive_retries_and_appended_rounds() {
    let (server, client) = client().await;
    let body = history(
        vec![
            call("run", None),
            call("read", Some("existing-call")),
            call("lookup", None),
            call("run", None),
        ],
        vec![
            response("lookup", Some("existing-result")),
            response("read", None),
            response("run", None),
            response("run", None),
        ],
    );
    let first = generate(
        &server,
        &client,
        &body.to_string(),
        "claude-opus-5-5-medium",
        GenerateMode::Json,
    )
    .await;
    let first_value: Value = serde_json::from_str(first.get()).unwrap();
    let id = first_value["contents"][0]["parts"][0]["functionCall"]["id"]
        .as_str()
        .unwrap();
    assert_eq!(
        first_value["contents"][1]["parts"][2]["functionResponse"]["id"],
        id
    );
    assert_eq!(
        first_value["contents"][1]["parts"][1]["functionResponse"]["id"],
        "existing-call"
    );
    assert_eq!(
        first_value["contents"][0]["parts"][2]["functionCall"]["id"],
        "existing-result"
    );
    let parallel_id = &first_value["contents"][0]["parts"][3]["functionCall"]["id"];
    assert!(parallel_id.as_str().is_some_and(|id| !id.is_empty()));
    assert_ne!(parallel_id, id);
    assert_eq!(
        first_value["contents"][1]["parts"][3]["functionResponse"]["id"],
        *parallel_id
    );
    let retry = generate(
        &server,
        &client,
        &body.to_string(),
        "claude-opus-5-5-medium",
        GenerateMode::Json,
    )
    .await;
    assert_eq!(first.get(), retry.get());
    let mut extended = body.clone();
    extended["contents"].as_array_mut().unwrap().extend([
        json!({"role":"model","parts":[call("run",None)]}),
        json!({"role":"user","parts":[response("run",None)]}),
    ]);
    let extended = generate(
        &server,
        &client,
        &extended.to_string(),
        "claude-opus-5-5-medium",
        GenerateMode::Json,
    )
    .await;
    let extended: Value = serde_json::from_str(extended.get()).unwrap();
    assert_eq!(
        &extended["contents"].as_array().unwrap()[..2],
        first_value["contents"].as_array().unwrap()
    );
    assert_ne!(
        extended["contents"][2]["parts"][0]["functionCall"]["id"],
        id
    );
    assert_eq!(
        extended["contents"][2]["parts"][0]["functionCall"]["id"],
        extended["contents"][3]["parts"][0]["functionResponse"]["id"]
    );

    // 客户端已有的 ID 即使占用补偿命名空间，也不能和新配对共用
    let collision = history(
        vec![call("run", None), call("read", Some(id)), call("run", None)],
        vec![
            response("run", None),
            response("read", Some(id)),
            response("run", None),
        ],
    );
    let collision = generate(
        &server,
        &client,
        &collision.to_string(),
        "claude-opus-5-5-medium",
        GenerateMode::Json,
    )
    .await;
    let collision: Value = serde_json::from_str(collision.get()).unwrap();
    assert_ne!(
        collision["contents"][0]["parts"][0]["functionCall"]["id"],
        id
    );
    assert_eq!(
        collision["contents"][0]["parts"][1]["functionCall"]["id"],
        id
    );
}

#[tokio::test]
async fn ambiguous_or_invalid_history_and_existing_ids_remain_unchanged() {
    let (server, client) = client().await;
    let mut cases = vec![
        history(
            vec![call("run", None), call("run", None)],
            vec![response("run", None)],
        ),
        history(
            vec![call("run", None)],
            vec![response("run", None), response("run", None)],
        ),
        history(
            vec![call("run", Some("a")), call("run", None)],
            vec![response("run", None), response("run", None)],
        ),
        history(
            vec![call("run", None), call("run", None)],
            vec![response("run", None), response("run", Some("b"))],
        ),
        history(
            vec![call("run", Some("a")), call("run", None)],
            vec![response("run", None), response("run", Some("a"))],
        ),
        history(
            vec![call("run", Some("a")), call("run", Some("b"))],
            vec![response("run", Some("b")), response("run", Some("a"))],
        ),
        history(vec![call("run", None)], vec![response("other", None)]),
        history(
            vec![call("run", Some("a"))],
            vec![response("run", Some("b"))],
        ),
        history(
            vec![call("run", Some("a"))],
            vec![response("run", Some("a"))],
        ),
        history(
            vec![call("run", Some("used")), call("read", Some("used"))],
            vec![response("run", None), response("read", Some("used"))],
        ),
        json!({"contents":[{"role":"model","parts":[call("run",None)]},{"role":"user","parts":[{"text":"intervening"}]},{"role":"user","parts":[response("run",None)]}]}),
        json!({"contents":[{"role":"user","parts":[response("run",None)]}]}),
    ];
    for id in [json!(null), json!(""), json!(42)] {
        let mut body = history(vec![call("run", None)], vec![response("run", None)]);
        body["contents"][0]["parts"][0]["functionCall"]["id"] = id;
        cases.push(body);
    }
    for body in cases {
        let outgoing = generate(
            &server,
            &client,
            &body.to_string(),
            "claude-opus-5-5-medium",
            GenerateMode::Json,
        )
        .await;
        let outgoing: Value = serde_json::from_str(outgoing.get()).unwrap();
        assert_eq!(outgoing["contents"], body["contents"]);
    }
}

#[tokio::test]
async fn compatibility_is_limited_to_native_claude_generation() {
    let (server, client) = client().await;
    let body = history(
        vec![call("run", None), call("run", None)],
        vec![response("run", None), response("run", None)],
    );
    for (model, mode) in [
        ("gemini-4-hydrogen", GenerateMode::Json),
        (
            "claude-opus-5-5-medium",
            GenerateMode::Chat { stream: false },
        ),
        ("claude-opus-5-5-medium", GenerateMode::WebSearch),
    ] {
        let outgoing = generate(&server, &client, &body.to_string(), model, mode).await;
        let outgoing: Value = serde_json::from_str(outgoing.get()).unwrap();
        assert_eq!(outgoing["contents"], body["contents"]);
    }
    client
        .count_tokens("token", body.to_string().as_bytes(), &[])
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    let envelope: Value = serde_json::from_slice(&requests.last().unwrap().body).unwrap();
    assert_eq!(envelope["request"]["contents"], body["contents"]);
}
