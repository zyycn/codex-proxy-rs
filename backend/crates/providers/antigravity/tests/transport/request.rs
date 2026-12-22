//! 系统指令合成、身份字段局部修改与其余 JSON 原始字节保留

use crate::{profile, transport::CloudCodeClient};
use serde_json::json;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

#[tokio::test]
async fn oauth_identity_edits_preserve_remaining_json_bytes_and_duplicate_business_fields() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{}})))
        .mount(&server)
        .await;
    let selection = profile::Selection {
        system_prompt: Some("OAuth fixture".into()),
        ..Default::default()
    };
    let client = CloudCodeClient::new(
        &server.uri().parse().unwrap(),
        None,
        &selection.resolve("2.34.0", None),
    )
    .unwrap();
    let instruction = r#""systemInstruction":{"parts":[{"text":"OAuth fixture"}]}"#;
    for (body, remaining) in [
        (
            r#"{ "contents" : [], "unknown":98765432109876543210987654, "unknown":1e+09, "tools" : [ { "functionDeclarations":[] } ] }"#,
            r#"{ "contents" : [], "unknown":98765432109876543210987654, "unknown":1e+09, "tools" : [ { "functionDeclarations":[] } ]"#,
        ),
        (
            r#"{"system_instruction":{}, "system\u0049nstruction":{},"contents":[],"systemInstruction":{}}"#,
            r#"{"contents":[]"#,
        ),
        (
            r#"{"labels":{"client":"gateway", "cascade_id" : "conversation", "goog-originating-service-id":"key-mode","goog-originating-logical-product-id":"key-mode","client":"again","custom" : 1e+09},"sessionId":"unchanged","contents":[{"parts":[{"thoughtSignature":"opaque","functionResponse":{"name":"tool","response":{"text":"auth_method=gateway"}}}]}]}"#,
            r#"{"labels":{ "cascade_id" : "conversation","custom" : 1e+09},"sessionId":"unchanged","contents":[{"parts":[{"thoughtSignature":"opaque","functionResponse":{"name":"tool","response":{"text":"auth_method=gateway"}}}]}]"#,
        ),
        (
            r#"{"labels":{"client":"gateway"},"contents":[]}"#,
            r#"{"labels":{},"contents":[]"#,
        ),
        (r#"{}"#, "{"),
        (r#"{"system_instruction":{}}"#, "{"),
    ] {
        client
            .generate(
                "account-project",
                "fixture-model",
                "fixture-access",
                body.as_bytes(),
                false.into(),
                &[],
            )
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let envelope: std::collections::BTreeMap<String, &serde_json::value::RawValue> =
            serde_json::from_slice(&requests.last().unwrap().body).unwrap();
        let suffix = if body.ends_with(" }") { " }" } else { "}" };
        let comma = if remaining == "{" { "" } else { "," };
        assert_eq!(
            envelope["request"].get(),
            format!("{remaining}{comma}{instruction}{suffix}")
        );
        assert_eq!(envelope["project"].get(), "\"account-project\"");
        assert_eq!(envelope["userAgent"].get(), "\"antigravity\"");
        assert_eq!(envelope["requestType"].get(), "\"agent\"");
    }
    for invalid in ["[]", "null", "{", "{} trailing"] {
        assert!(
            client
                .generate(
                    "account-project",
                    "fixture-model",
                    "fixture-access",
                    invalid.as_bytes(),
                    false.into(),
                    &[]
                )
                .await
                .is_err()
        );
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 6);
}

#[tokio::test]
async fn generation_and_count_preserve_client_rules_and_instruction_metadata() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"response":{}})))
        .mount(&server)
        .await;
    Mock::given(path("/v1internal:countTokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"totalTokens":42})))
        .mount(&server)
        .await;
    let selection = profile::Selection {
        system_prompt: Some("Configured prompt".into()),
        ..Default::default()
    };
    let client = CloudCodeClient::new(
        &server.uri().parse().unwrap(),
        None,
        &selection.resolve("2.34.0", None),
    )
    .unwrap();
    // CLI 1.5.18 Gateway 请求把全局和项目规则放在系统指令中
    let parts = r#"{"text":"Client tool instructions"},{ "text" : "<user_rules><user_global>Global rule</user_global><workspace>Project rule</workspace></user_rules>", "extension":1e+09 }"#;
    let instruction =
        format!(r#"{{"role":"system", "extension":98765432109876543210987654,"parts":[{parts}]}}"#);
    for field in [
        "systemInstruction",
        "system_instruction",
        "system\\u0049nstruction",
    ] {
        let body = format!(r#"{{"{field}":{instruction},"contents":[]}}"#);
        client
            .generate(
                "project",
                "model",
                "token",
                body.as_bytes(),
                false.into(),
                &[],
            )
            .await
            .unwrap();
        client
            .count_tokens("token", body.as_bytes(), &[])
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        for request in requests.iter().rev().take(2) {
            let body: std::collections::BTreeMap<String, &serde_json::value::RawValue> =
                serde_json::from_slice(&request.body).unwrap();
            let body: std::collections::BTreeMap<String, &serde_json::value::RawValue> =
                serde_json::from_str(body["request"].get()).unwrap();
            assert_eq!(
                body["systemInstruction"].get(),
                format!(
                    r#"{{"role":"system", "extension":98765432109876543210987654,"parts":[{{"text":"Configured prompt"}},{parts}]}}"#
                )
            );
            assert!(!body.contains_key("system_instruction"));
        }
    }
}

#[tokio::test]
async fn cli_agent_sessions_survive_multiple_steps_without_overwriting_client_values() {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:streamGenerateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("data: {}\n\n", "text/event-stream"))
        .mount(&server)
        .await;
    Mock::given(wiremock::matchers::any())
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"response":{},"totalTokens":1})),
        )
        .with_priority(10)
        .mount(&server)
        .await;
    let profile = profile::Selection {
        client: profile::ClientKind::Cli,
        ..Default::default()
    }
    .resolve("1.6.1", Some(1048171266));
    let client = CloudCodeClient::new(&server.uri().parse().unwrap(), None, &profile).unwrap();
    let cascade = "00000000-0000-4000-8000-000000000001";
    let trajectory = "00000000-0000-4000-8000-000000000002";
    let mut body = json!({"contents":[],"labels":{
        "client":"gateway", "trajectory_source":"CORTEX_TRAJECTORY_SOURCE_CLI",
        "cascade_id":cascade, "trajectory_id":trajectory
    }});
    let send = async |body: &serde_json::Value, mode| {
        let bytes = serde_json::to_vec(body).unwrap();
        if let Some(mode) = mode {
            client
                .generate("project", "model", "token", &bytes, mode, &[])
                .await
                .unwrap();
        } else {
            client.count_tokens("token", &bytes, &[]).await.unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        requests
            .last()
            .unwrap()
            .body_json::<serde_json::Value>()
            .unwrap()
    };
    use crate::transport::GenerateMode::{Json, Stream, WebSearch};
    for (index, step) in [("0", "1"), ("2", "3"), ("4", "5")] {
        body["labels"]["last_step_index"] = json!(index);
        let before = chrono::Utc::now().timestamp_millis();
        let envelope = send(&body, Some(Stream)).await;
        let id = envelope["requestId"]
            .as_str()
            .unwrap()
            .split('/')
            .collect::<Vec<_>>();
        let timestamp = id[2].parse::<i64>().unwrap();
        assert!((before..=chrono::Utc::now().timestamp_millis()).contains(&timestamp));
        assert_eq!(id, ["agent", cascade, id[2], trajectory, step]);
        let request = &envelope["request"];
        assert_eq!(request["sessionId"], "-2808184598273927518");
        assert_eq!(request["labels"]["cascade_id"], cascade);
        assert!(request["labels"].get("client").is_none());
    }
    for (field, other) in [("sessionId", "session_id"), ("session_id", "sessionId")] {
        let mut supplied = body.clone();
        supplied[field] = json!("original");
        let envelope = send(&supplied, Some(Json)).await;
        assert!(envelope["requestId"].is_string());
        assert_eq!(envelope["request"][field], "original");
        assert!(envelope["request"].get(other).is_none());
    }
    let no_ids = |envelope: serde_json::Value| {
        assert!(envelope.get("requestId").is_none());
        assert!(envelope["request"].get("sessionId").is_none());
    };
    no_ids(send(&body, None).await);
    no_ids(send(&body, Some(WebSearch)).await);
    for (field, invalid) in [
        ("cascade_id", "bad/identifier"),
        ("trajectory_id", ""),
        ("last_step_index", "4294967295"),
        ("trajectory_source", "other"),
    ] {
        let mut invalid_body = body.clone();
        invalid_body["labels"][field] = json!(invalid);
        no_ids(send(&invalid_body, Some(Json)).await);
    }
}

#[tokio::test]
async fn oauth_filters_local_fingerprint_state_without_changing_business_data_or_key_upstreams() {
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"response":{},"totalTokens":1})),
        )
        .mount(&server)
        .await;
    let profile = profile::Selection::default().resolve("8.4.2", Some(1_234_567_890));
    let oauth = CloudCodeClient::new(&server.uri().parse().unwrap(), None, &profile).unwrap();
    let api_key = crate::transport::GenAiClient::new(server.uri().parse().unwrap(), None).unwrap();
    for state in [
        r#""hasFingerprintSet":true,"has_fingerprint_set":false,"hasFingerprintSet":false,"#,
        r#""has_fingerprint_set":true,"hasFingerprintSet":false,"#,
        "",
    ] {
        let body = format!(
            r#"{{{state}"contents":[{{"parts":[{{"functionCall":{{"name":"tool","args":{{"hasFingerprintSet":true,"has_fingerprint_set":false}}}}}}]}}],"tools":[{{"functionDeclarations":[{{"name":"tool","parameters":{{"type":"OBJECT","properties":{{"hasFingerprintSet":{{"type":"BOOLEAN"}}}}}}}}]}}]}}"#
        );
        oauth
            .generate(
                "project",
                "model",
                "oauth-token",
                body.as_bytes(),
                false.into(),
                &[],
            )
            .await
            .unwrap();
        oauth
            .count_tokens("oauth-token", body.as_bytes(), &[])
            .await
            .unwrap();
        api_key
            .execute(
                "model",
                "upstream-key",
                body.as_bytes(),
                "generateContent",
                &[],
            )
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let key_request = requests.last().unwrap();
        assert_eq!(key_request.body, body.as_bytes());
        assert_eq!(key_request.headers["x-goog-api-key"], "upstream-key");
        let original: serde_json::Value = serde_json::from_str(&body).unwrap();
        for request in requests.iter().rev().skip(1).take(2) {
            let envelope: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let request_body = &envelope["request"];
            assert!(request_body.get("hasFingerprintSet").is_none());
            assert!(request_body.get("has_fingerprint_set").is_none());
            assert_eq!(request_body["contents"], original["contents"]);
            assert_eq!(request_body["tools"], original["tools"]);
            assert_eq!(request.headers["authorization"], "Bearer oauth-token");
        }
    }
}
