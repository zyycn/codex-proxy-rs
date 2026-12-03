//! 原生签名透传、封套识别、模型互切清理和输入计数的历史保留

use crate::{
    profile,
    transport::{self, CloudCodeClient},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::TryStreamExt;
use gateway_core::{
    lifecycle::{CancellationToken, Deadline},
    routing::UpstreamModelId,
};
use serde_json::{Value, json, value::RawValue};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

// 按官方 CLI 样本的封套构造，密文使用测试字节，不包含真实账号签名
fn bytes_field(number: u8, value: &[u8]) -> Vec<u8> {
    let mut output = vec![(number << 3) | 2];
    let mut len = value.len();
    while len >= 128 {
        output.push((len as u8 & 0x7f) | 0x80);
        len >>= 7;
    }
    output.push(len as u8);
    output.extend_from_slice(value);
    output
}

fn claude_envelope(channel_id: u8) -> Vec<u8> {
    let mut channel = vec![8, channel_id, 16, 2, 24, 2, 56, 1];
    channel.extend(bytes_field(8, b"thinking"));
    let mut container = bytes_field(1, &channel);
    container.extend(bytes_field(5, &[0x42; 160]));
    let mut envelope = vec![8, 4];
    envelope.extend(bytes_field(2, &container));
    envelope.extend([24, 1]);
    envelope
}

fn claude_signature() -> String {
    STANDARD.encode(STANDARD.encode(claude_envelope(20)))
}

fn gemini_envelope() -> Vec<u8> {
    let mut opaque = vec![1, 2, 3, 4, 5];
    opaque.extend([0x42; 160]);
    bytes_field(2, &bytes_field(1, &opaque))
}

fn gemini_signature() -> String {
    STANDARD.encode(gemini_envelope())
}

async fn fixture(reply: &str) -> (MockServer, CloudCodeClient) {
    let server = MockServer::start().await;
    Mock::given(path("/v1internal:generateContent"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(format!(r#"{{"response":{reply}}}"#), "application/json"),
        )
        .mount(&server)
        .await;
    Mock::given(path("/v1internal:streamGenerateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("id: signature-frame\ndata: {{\"response\":{reply}}}\n\n"),
            "text/event-stream",
        ))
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

async fn response(client: &CloudCodeClient, model: &str, stream: bool) -> (String, Value) {
    let response = client
        .generate(
            "project",
            model,
            "token",
            br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
            stream.into(),
            &[],
        )
        .await
        .unwrap();
    let events = transport::events(
        response,
        transport::ResponseContext {
            stream,
            model: UpstreamModelId::new(model).unwrap(),
            deadline: Deadline::default(),
            cancel: CancellationToken::new(),
            token: "token".into(),
            pricing: None,
            started_at: std::time::Instant::now(),
        },
    )
    .try_collect::<Vec<_>>()
    .await
    .unwrap();
    let wire = events[0].wire_event().unwrap();
    let raw = if stream {
        let sse = std::str::from_utf8(wire.raw_sse_frame().unwrap()).unwrap();
        assert!(sse.contains("id: signature-frame"));
        sse.lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap()
            .to_owned()
    } else {
        std::str::from_utf8(wire.raw_json_body().unwrap())
            .unwrap()
            .to_owned()
    };
    let value = serde_json::from_str(&raw).unwrap();
    (raw, value)
}

async fn sent(server: &MockServer) -> Value {
    let requests = server.received_requests().await.unwrap();
    serde_json::from_slice::<Value>(&requests.last().unwrap().body).unwrap()["request"].clone()
}

#[tokio::test]
async fn native_signature_round_trip_preserves_own_thoughts_and_removes_foreign_thoughts() {
    // 官方 CLI Gateway 把 Claude 思考文本和末尾签名重排到同一 model 轮次的不同 part
    for (source, other, original) in [
        (
            "claude-opus-5-5-medium",
            "gemini-4-hydrogen-medium",
            claude_signature(),
        ),
        (
            "gemini-4-hydrogen-medium",
            "claude-opus-5-5-medium",
            gemini_signature(),
        ),
    ] {
        let reply = format!(
            r#"{{ "responseId":"r","candidates":[{{"content":{{"role":"model","parts":[{{"thought":true,"text":"reasoning","thoughtSignature":"{original}"}}]}},"finishReason":"STOP"}}],"extension":1e+09,"extension":98765432109876543210987654 }}"#
        );
        let (server, client) = fixture(&reply).await;
        for stream in [false, true] {
            let (raw, value) = response(&client, source, stream).await;
            let signature = value["candidates"][0]["content"]["parts"][0]["thoughtSignature"]
                .as_str()
                .unwrap();
            assert_eq!(signature, original);
            assert_eq!(raw, reply);
            let history = json!({
                "systemInstruction":{"parts":[{"text":"client instruction"}]},
                "labels":{"client":"gateway","cascade_id":"conversation"},
                "contents":[
                {"role":"user","parts":[{"text":"first"}]},
                {"role":"model","parts":[{"thought":true,"text":"reasoning"},{"text":"answer","thoughtSignature":signature}]},
                {"role":"user","parts":[{"text":"next"}]}
            ]});
            let body = serde_json::to_string(&history).unwrap();
            // 借用视图遇到转义字符串仍须识别同一来源，并与身份字段、系统提示处理共存
            let body = if stream {
                body.replace(r#""contents""#, r#""con\u0074ents""#)
                    .replace(r#""model""#, r#""mo\u0064el""#)
                    .replace(
                        signature,
                        &format!(r"\u{:04x}{}", signature.as_bytes()[0], &signature[1..]),
                    )
            } else {
                body
            };
            for target in [source, other] {
                client
                    .generate(
                        "project",
                        target,
                        "token",
                        body.as_bytes(),
                        stream.into(),
                        &[],
                    )
                    .await
                    .unwrap();
                let request = sent(&server).await;
                assert_eq!(request["labels"], json!({"cascade_id":"conversation"}));
                assert_eq!(
                    request["systemInstruction"]["parts"]
                        .as_array()
                        .unwrap()
                        .last(),
                    Some(&history["systemInstruction"]["parts"][0])
                );
                assert_eq!(request["contents"][0], history["contents"][0]);
                assert_eq!(request["contents"][2], history["contents"][2]);
                let parts = &request["contents"][1]["parts"];
                if target == source {
                    assert_eq!(parts[0], history["contents"][1]["parts"][0]);
                    assert_eq!(
                        parts[1],
                        json!({"text":"answer","thoughtSignature":original})
                    );
                } else {
                    assert_eq!(parts, &json!([{"text":"answer"}]));
                }
            }
            client
                .count_tokens("token", body.as_bytes(), &[])
                .await
                .unwrap();
            let request = sent(&server).await;
            assert!(request.get("labels").is_none());
            assert_eq!(
                request["contents"][1]["parts"][0],
                history["contents"][1]["parts"][0]
            );
            assert_eq!(
                request["contents"][1]["parts"][1]["thoughtSignature"],
                original
            );
        }
        assert_eq!(response(&client, "other-model", true).await.0, reply);
    }
}

#[tokio::test]
async fn foreign_tool_history_keeps_calls_results_and_valid_gemini_signatures() {
    let (server, client) = fixture("{}").await;
    let claude = claude_signature();
    let gemini = gemini_signature();
    let history = json!({"contents":[
        {"role":"model","parts":[{"thought":true,"text":"old reasoning","thoughtSignature":claude},{"thoughtSignature":claude}]},
        {"role":"model","parts":[{"thought":true,"text":"old reasoning"},
            {"text":"old answer","thoughtSignature":claude},
            {"functionCall":{"name":"first","args":{"thoughtSignature":"business data"}},"thought":true,"thoughtSignature":claude},
            {"functionCall":{"name":"second","args":{}}}]},
        {"role":"user","parts":[{"functionResponse":{"name":"first","response":{"ok":true}}},{"functionResponse":{"name":"second","response":{"ok":false}}}]},
        {"role":"model","parts":[{"thought":true,"text":"current reasoning"},{"functionCall":{"name":"third","args":{}},"thoughtSignature":gemini}]}
    ]});
    let body = serde_json::to_string(&history).unwrap().replace(
        r#""args":{"thoughtSignature":"business data"}"#,
        r#""args":{ "thoughtSignature":"business data", "n":1e+09,"n":98765432109876543210987654 }"#,
    );
    client
        .generate(
            "project",
            "gemini-4-hydrogen-medium",
            "token",
            body.as_bytes(),
            true.into(),
            &[],
        )
        .await
        .unwrap();
    let request = sent(&server).await;
    let requests = server.received_requests().await.unwrap();
    assert!(std::str::from_utf8(&requests.last().unwrap().body).unwrap()
        .contains(r#"{ "thoughtSignature":"business data", "n":1e+09,"n":98765432109876543210987654 }"#));
    let contents = request["contents"].as_array().unwrap();
    assert_eq!(contents.len(), 3);
    assert_eq!(contents[0]["parts"][0], json!({"text":"old answer"}));
    assert_eq!(
        contents[0]["parts"][1]["thoughtSignature"],
        "skip_thought_signature_validator"
    );
    assert_eq!(contents[0]["parts"][1]["functionCall"]["name"], "first");
    assert!(contents[0]["parts"][1].get("thought").is_none());
    assert_eq!(contents[0]["parts"][2], history["contents"][1]["parts"][3]);
    assert_eq!(contents[1], history["contents"][2]);
    assert_eq!(contents[2]["parts"][0], history["contents"][3]["parts"][0]);
    assert_eq!(contents[2]["parts"][1]["thoughtSignature"], gemini);
}

#[tokio::test]
async fn unknown_or_malformed_history_is_not_reinterpreted() {
    let (server, client) = fixture("{}").await;
    for body in [
        r#"{ "contents" : [ { "role":"model", "parts" : [{"thought":true,"text":"keep"},{"text":"answer","thoughtSignature":"b3BhcXVl"},{"functionCall":{"name":"x","args":{"n":1e+09,"n":98765432109876543210987654}}}] } ] }"#,
        r#"{"contents":[{"role":"model","parts":[{"thoughtSignature":123}]}]}"#,
    ] {
        client
            .generate(
                "project",
                "gemini-4-hydrogen",
                "token",
                body.as_bytes(),
                false.into(),
                &[],
            )
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        let envelope: std::collections::BTreeMap<String, &RawValue> =
            serde_json::from_slice(&requests.last().unwrap().body).unwrap();
        let request: std::collections::BTreeMap<String, &RawValue> =
            serde_json::from_str(envelope["request"].get()).unwrap();
        let original: std::collections::BTreeMap<String, &RawValue> =
            serde_json::from_str(body).unwrap();
        assert_eq!(request["contents"].get(), original["contents"].get());
    }
}

#[tokio::test]
async fn envelope_recognition_preserves_unknown_truncated_and_ambiguous_signatures() {
    let (server, client) = fixture("{}").await;
    let mut duplicate_version = claude_envelope(20);
    duplicate_version.extend([8, 4]);
    let mut duplicate_container = claude_envelope(20);
    duplicate_container.extend(bytes_field(2, &[]));
    let mut future_version = claude_envelope(20);
    future_version[1] = 5;
    let mut truncated = claude_envelope(20);
    truncated.pop();
    let mut gemini_with_trailer = gemini_envelope();
    gemini_with_trailer.extend([24, 1]);
    let mut claude_with_extension = claude_envelope(21);
    claude_with_extension.extend([0x25, 1, 2, 3, 4]);
    let mut rotated_key = vec![1, 9, 8, 7, 6];
    rotated_key.extend([0x42; 32]);
    let double = |value: Vec<u8>| STANDARD.encode(STANDARD.encode(value));
    for (signature, source) in [
        (double(claude_with_extension), Some("claude")),
        (STANDARD.encode(claude_envelope(20)), Some("claude")),
        (
            STANDARD.encode(bytes_field(2, &bytes_field(1, &rotated_key))),
            Some("gemini"),
        ),
        (double(duplicate_version), None),
        (double(duplicate_container), None),
        (double(future_version), None),
        (double(truncated), None),
        (STANDARD.encode(gemini_with_trailer), None),
        (
            STANDARD.encode(bytes_field(2, &bytes_field(1, &[0x42; 160]))),
            None,
        ),
        (
            STANDARD.encode([
                0x12, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 2,
            ]),
            None,
        ),
        (STANDARD.encode([8, 4, 0, 0]), None),
        ("CA==".to_owned(), None),
        ("not-base64".to_owned(), None),
        ("skip_thought_signature_validator".to_owned(), None),
    ] {
        let history = json!({"contents":[{"role":"model","parts":[
            {"thought":true,"text":"reasoning"},
            {"text":"answer","thought_signature":signature}
        ]}]});
        let body = serde_json::to_vec(&history).unwrap();
        for target in ["claude", "gemini"] {
            client
                .generate(
                    "project",
                    &format!("{target}-fixture"),
                    "token",
                    &body,
                    false.into(),
                    &[],
                )
                .await
                .unwrap();
            let request = sent(&server).await;
            if source.is_some_and(|source| source != target) {
                assert_eq!(request["contents"][0]["parts"], json!([{"text":"answer"}]));
            } else {
                assert_eq!(request["contents"], history["contents"]);
            }
        }
    }
}

#[tokio::test]
async fn mixed_sources_do_not_assign_unsigned_thoughts_to_a_foreign_signature() {
    let (server, client) = fixture("{}").await;
    let history = json!({"contents":[{"role":"model","parts":[
        {"thought":true,"text":"unsigned reasoning"},
        {"thought":true,"text":"foreign reasoning","thoughtSignature":claude_signature()},
        {"thought":true,"text":"unknown reasoning","thoughtSignature":"opaque"},
        {"text":"answer","thoughtSignature":gemini_signature()}
    ]}]});
    client
        .generate(
            "project",
            "gemini-4-hydrogen",
            "token",
            &serde_json::to_vec(&history).unwrap(),
            false.into(),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        sent(&server).await["contents"][0]["parts"],
        json!([
            history["contents"][0]["parts"][0],
            history["contents"][0]["parts"][2],
            history["contents"][0]["parts"][3]
        ])
    );
}
