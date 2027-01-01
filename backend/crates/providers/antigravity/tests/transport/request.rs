//! 系统指令合成、身份字段局部修改与其余 JSON 原始字节保留

use crate::{profile, transport::AiCodeClient};
use serde_json::json;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

#[tokio::test]
async fn oauth_identity_edits_preserve_remaining_json_bytes_and_duplicate_business_fields() {
    let server = MockServer::start().await;
    Mock::given(path("/v1alpha:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;
    let selection = profile::Selection {
        system_prompt: Some("OAuth fixture".into()),
        ..Default::default()
    };
    let client = AiCodeClient::new(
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
                "account-tier",
                "fixture-model",
                "fixture-access",
                body.as_bytes(),
                false.into(),
                &[],
            )
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let outgoing = std::str::from_utf8(&requests.last().unwrap().body).unwrap();
        let suffix = if body.ends_with(" }") { " }" } else { "}" };
        let comma = if remaining == "{" { "" } else { "," };
        assert_eq!(
            outgoing,
            format!(
                "{remaining}{comma}{instruction},\"aicode\":{{\"experience\":\"fixture-model\"}},\"entitlement\":{{\"userTier\":\"account-tier\"}}{suffix}"
            )
        );
    }
    for invalid in ["[]", "null", "{", "{} trailing"] {
        assert!(
            client
                .generate(
                    "account-tier",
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
async fn generation_preserves_client_rules_and_instruction_metadata() {
    let server = MockServer::start().await;
    Mock::given(path("/v1alpha:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;
    let selection = profile::Selection {
        system_prompt: Some("Configured prompt".into()),
        ..Default::default()
    };
    let client = AiCodeClient::new(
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
        let requests = server.received_requests().await.unwrap();
        let request = requests.last().expect("generation request");
        let body: std::collections::BTreeMap<String, &serde_json::value::RawValue> =
            serde_json::from_slice(&request.body).unwrap();
        assert_eq!(
            body["systemInstruction"].get(),
            format!(
                r#"{{"role":"system", "extension":98765432109876543210987654,"parts":[{{"text":"Configured prompt"}},{parts}]}}"#
            )
        );
        assert!(!body.contains_key("system_instruction"));
    }
}

#[tokio::test]
async fn cli_agent_sessions_survive_multiple_steps_without_overwriting_client_values() {
    let server = MockServer::start().await;
    Mock::given(path("/v1alpha:streamGenerateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("data: {}\n\n", "text/event-stream"))
        .mount(&server)
        .await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .with_priority(10)
        .mount(&server)
        .await;
    let profile = profile::Selection {
        client: profile::ClientKind::Cli,
        ..Default::default()
    }
    .resolve("1.6.1", Some(1048171266));
    let client = AiCodeClient::new(&server.uri().parse().unwrap(), None, &profile).unwrap();
    let cascade = "00000000-0000-4000-8000-000000000001";
    let trajectory = "00000000-0000-4000-8000-000000000002";
    let mut body = json!({"contents":[],"labels":{
        "client":"gateway", "trajectory_source":"CORTEX_TRAJECTORY_SOURCE_CLI",
        "cascade_id":cascade, "trajectory_id":trajectory
    }});
    let send = async |body: &serde_json::Value, mode| {
        let bytes = serde_json::to_vec(body).unwrap();
        client
            .generate("fixture-tier", "model", "token", &bytes, mode, &[])
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        requests
            .last()
            .unwrap()
            .body_json::<serde_json::Value>()
            .unwrap()
    };
    use crate::transport::GenerateMode::{Json, Stream, WebSearch};
    for index in ["0", "2", "4"] {
        body["labels"]["last_step_index"] = json!(index);
        let request = send(&body, Stream).await;
        assert!(request.get("requestId").is_none());
        assert_eq!(request["sessionId"], "-2808184598273927518");
        assert_eq!(request["labels"]["cascade_id"], cascade);
        assert!(request["labels"].get("client").is_none());
    }
    for (field, other) in [("sessionId", "session_id"), ("session_id", "sessionId")] {
        let mut supplied = body.clone();
        supplied[field] = json!("original");
        let envelope = send(&supplied, Json).await;
        assert!(envelope.get("requestId").is_none());
        assert_eq!(envelope[field], "original");
        assert!(envelope.get(other).is_none());
    }
    let no_ids = |envelope: serde_json::Value| {
        assert!(envelope.get("requestId").is_none());
        assert!(envelope.get("sessionId").is_none());
    };
    no_ids(send(&body, WebSearch).await);
    for (field, invalid) in [
        ("cascade_id", "bad/identifier"),
        ("trajectory_id", ""),
        ("last_step_index", "not-a-number"),
        ("trajectory_source", "other"),
    ] {
        let mut invalid_body = body.clone();
        invalid_body["labels"][field] = json!(invalid);
        no_ids(send(&invalid_body, Json).await);
    }
}

#[tokio::test]
async fn desktop_agent_steps_share_a_session_and_only_cloud_code_wraps_the_request_id() {
    use crate::transport::{ClientPool, GenerateMode, Generation, Route};

    let server = MockServer::start().await;
    for path_name in [
        "/v1internal:streamGenerateContent",
        "/v1alpha:streamGenerateContent",
    ] {
        Mock::given(path(path_name))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("data: {}\n\n", "text/event-stream"),
            )
            .mount(&server)
            .await;
    }
    let profile = profile::Selection::default().resolve("2.43.1", None);
    let client = ClientPool::default()
        .client(
            Default::default(),
            &server.uri().parse().unwrap(),
            &super::client_account(None),
            &profile,
            &[],
        )
        .unwrap();
    let cascade = "00000000-0000-4000-8000-000000000001";
    let trajectory = "00000000-0000-4000-8000-000000000002";
    // 桌面端重试沿用生成标签，轨迹已追加失败步骤
    for (index, step, generation) in [("0", 1, 0), ("1", 2, 0), ("3", 4, 1)] {
        let labels = json!({
            "trajectory_source":"CORTEX_TRAJECTORY_SOURCE_CASCADE_CLIENT",
            "cascade_id":cascade, "trajectory_id":trajectory, "last_step_index":index,
            "request_id":format!("{trajectory}-{generation}")
        });
        let body = serde_json::to_vec(&json!({
            "contents":[{"role":"user","parts":[{"text":"hello"}]}], "labels":labels
        }))
        .unwrap();
        for prediction_tier in [None, Some("fixture-tier".to_owned())] {
            client
                .generate(
                    &Route::Project {
                        project: "owned".into(),
                        prediction_tier,
                    },
                    None,
                    Generation {
                        model: "model",
                        token: "fixture",
                        body: &body,
                        mode: GenerateMode::Stream,
                        headers: &[],
                    },
                )
                .await
                .unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        let [cloud, ai] = requests.last_chunk::<2>().unwrap();
        let cloud: serde_json::Value = cloud.body_json().unwrap();
        let ai: serde_json::Value = ai.body_json().unwrap();
        for request in [&cloud["request"], &ai] {
            assert_eq!(request["sessionId"], "-2808184598273927518");
            assert_eq!(request["labels"], labels);
            assert!(request.get("requestId").is_none());
        }
        let id = cloud["requestId"].as_str().unwrap();
        let timestamp = id
            .strip_prefix(&format!("agent/{cascade}/"))
            .unwrap()
            .strip_suffix(&format!("/{trajectory}/{step}"))
            .unwrap();
        assert_eq!(timestamp.len(), 13);
        assert!(timestamp.bytes().all(|b| b.is_ascii_digit()));
    }
}

#[tokio::test]
async fn oauth_filters_local_fingerprint_state_without_changing_business_data_or_key_upstreams() {
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;
    let profile = profile::Selection::default().resolve("8.4.2", Some(1_234_567_890));
    let oauth = AiCodeClient::new(&server.uri().parse().unwrap(), None, &profile).unwrap();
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
        let [oauth_request, key_request] = requests
            .last_chunk::<2>()
            .expect("OAuth and API key requests");
        assert_eq!(key_request.body, body.as_bytes());
        assert_eq!(key_request.headers["x-goog-api-key"], "upstream-key");
        let original: serde_json::Value = serde_json::from_str(&body).unwrap();
        let request_body: serde_json::Value = serde_json::from_slice(&oauth_request.body).unwrap();
        assert!(request_body.get("hasFingerprintSet").is_none());
        assert!(request_body.get("has_fingerprint_set").is_none());
        assert_eq!(request_body["contents"], original["contents"]);
        assert_eq!(request_body["tools"], original["tools"]);
        assert_eq!(oauth_request.headers["authorization"], "Bearer oauth-token");
    }
}
