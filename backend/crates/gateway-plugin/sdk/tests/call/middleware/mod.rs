//! 验证中间件挂载、正文模式、增量头部与二进制帧的线协议合同

mod outbound;

use gateway_plugin_sdk::{
    Capability, Stage,
    call::middleware::{
        AccountRelation, MiddlewareBodyDisposition, MiddlewareBodyFrame, MiddlewareBodyFraming,
        MiddlewareBodyHandle, MiddlewareBodyReadResult, MiddlewareHeader, MiddlewareHeaderMutation,
        MiddlewareMount, MiddlewareNextRequest, MiddlewareNextResponse, MiddlewareRequestBody,
        MiddlewareRequestHead, MiddlewareResponseBody, MiddlewareResponseHead, MiddlewareTransport,
    },
};
use serde_json::json;

#[test]
fn endpoint_metadata_can_omit_account_selection() {
    use gateway_plugin_sdk::call::model::facts::ProviderCallMetadata;

    let mut metadata = json!({"provider":"p-team", "transport":"plugin"});
    for expected in [None, Some("account")] {
        if let Some(id) = expected {
            metadata["provider_account_id"] = json!(id);
        }
        let decoded: ProviderCallMetadata = serde_json::from_value(metadata.clone()).unwrap();
        assert_eq!(decoded.provider_account_id.as_deref(), expected);
        assert_eq!(
            serde_json::to_value(decoded).unwrap()["provider_account_id"],
            json!(expected)
        );
    }
}

#[test]
fn settings_replacement_preserves_explicit_null_for_host_validation() {
    let preserved: MiddlewareNextRequest =
        serde_json::from_value(json!({"body":"preserve"})).unwrap();
    assert!(preserved.settings.is_none());
    let replaced: MiddlewareNextRequest =
        serde_json::from_value(json!({"body":"preserve", "settings":null})).unwrap();
    assert_eq!(replaced.settings, Some(serde_json::Value::Null));
}

#[test]
fn middleware_capability_and_mounts_have_one_stable_wire_vocabulary() {
    assert_eq!(
        serde_json::to_value(Capability::Middleware).unwrap(),
        "middleware"
    );
    assert_eq!(serde_json::to_value(Stage::Request).unwrap(), "request");
    assert_eq!(serde_json::to_value(Stage::Attempt).unwrap(), "attempt");
    assert_eq!(
        serde_json::to_value(MiddlewareMount::Request).unwrap(),
        "request"
    );
    assert_eq!(
        serde_json::to_value(MiddlewareMount::Attempt).unwrap(),
        "attempt"
    );
}

#[test]
fn middleware_request_keeps_body_out_of_json_and_rejects_unknown_fields() {
    let request = MiddlewareRequestHead {
        body_omitted: false,
        settings_sources: serde_json::Value::Null,
        settings: serde_json::Value::Null,
        client_key_id: "fixture-key".into(),
        account_group_ids: vec!["fixture-group".into()],
        request_id: "request-1".into(),
        mount: MiddlewareMount::Attempt,
        attempt_index: Some(2),
        operation: "generate".into(),
        protocol: "openai".into(),
        endpoint: "responses".into(),
        transport: MiddlewareTransport::HttpSse,
        provider: Some("openai".into()),
        model: Some("gpt-5".into()),
        account_id: Some("account-1".into()),
        account_relation: AccountRelation::Same,
        headers: vec![MiddlewareHeader {
            name: "x-feature".into(),
            value: b"enabled".to_vec(),
        }],
    };
    let wire = serde_json::to_value(&request).unwrap();
    assert_eq!(wire["mount"], "attempt");
    assert_eq!(wire["account_relation"], "same");
    let mut missing = wire.clone();
    missing.as_object_mut().unwrap().remove("account_relation");
    assert!(serde_json::from_value::<MiddlewareRequestHead>(missing).is_err());
    assert_eq!(wire["transport"], "http_sse");
    assert_eq!(wire["headers"][0]["value"], "ZW5hYmxlZA==");
    assert!(wire.get("body").is_none());
    super::assert_rejects_unknown_field::<MiddlewareRequestHead>(wire);
}

#[test]
fn next_distinguishes_preserve_from_replace_empty_and_uses_incremental_headers() {
    let preserve = MiddlewareNextRequest {
        settings: None,
        protocol: None,
        header_mutations: Vec::new(),
        body: MiddlewareRequestBody::Preserve,
        capabilities: None,
    };
    assert_eq!(
        serde_json::to_value(preserve).unwrap(),
        json!({"header_mutations":[],"body":"preserve"})
    );

    let replace = MiddlewareNextRequest {
        settings: None,
        protocol: Some("xai".into()),
        header_mutations: vec![
            MiddlewareHeaderMutation::Remove {
                name: "x-old".into(),
            },
            MiddlewareHeaderMutation::Append {
                name: "x-new".into(),
                value: vec![0, 255],
            },
        ],
        body: MiddlewareRequestBody::Replace,
        capabilities: None,
    };
    let wire = serde_json::to_value(&replace).unwrap();
    assert_eq!(
        wire,
        json!({
            "protocol":"xai",
            "header_mutations":[
                {"operation":"remove","name":"x-old"},
                {"operation":"append","name":"x-new","value":"AP8="}
            ],
            "body":"replace"
        })
    );
    assert!(serde_json::from_value::<MiddlewareNextRequest>(wire).unwrap() == replace);
    for value in [json!([0, 255]), json!("AP8"), json!("!")] {
        let append = json!({"operation":"append", "name":"x-new", "value":value});
        assert!(serde_json::from_value::<MiddlewareHeaderMutation>(append).is_err());
    }
}

#[test]
fn response_body_modes_distinguish_transfer_empty_and_plugin_stream() {
    let handle = MiddlewareBodyHandle {
        handle: "opaque-response-body".into(),
        framing: MiddlewareBodyFraming::SseEvent,
    };
    let next = MiddlewareNextResponse {
        metadata: None,
        response: "opaque-response".into(),
        protocol: "openai".into(),
        status: 200,
        headers: Vec::new(),
        body: Some(handle.clone()),
    };
    assert_eq!(
        serde_json::to_value(next).unwrap(),
        json!({
            "response":"opaque-response","protocol":"openai","status":200,"headers":[],
            "body":{"handle":"opaque-response-body","framing":"sse_event"}
        })
    );

    let pass_through = MiddlewareResponseHead {
        response: Some("opaque-response".into()),
        protocol: None,
        status: None,
        header_mutations: Vec::new(),
        body: MiddlewareResponseBody::PassThrough { body: handle },
    };
    let mut extra = serde_json::to_value(&pass_through).unwrap();
    assert_eq!(extra["body"]["kind"], "pass_through");
    extra["plugin_extra"] = json!(true);
    extra["body"]["plugin_extra"] = json!(true);
    extra["body"]["body"]["plugin_extra"] = json!(true);
    assert!(serde_json::from_value::<MiddlewareResponseHead>(extra).unwrap() == pass_through);
    assert_eq!(
        serde_json::to_value(MiddlewareResponseBody::Empty).unwrap(),
        json!({"kind":"empty"})
    );
    assert_eq!(
        serde_json::to_value(MiddlewareResponseBody::Stream {
            framing: MiddlewareBodyFraming::JsonDocument,
        })
        .unwrap(),
        json!({"kind":"stream","framing":"json_document"})
    );
}

#[test]
fn body_read_metadata_and_binary_frame_keep_raw_bytes_out_of_json() {
    let metadata = MiddlewareBodyReadResult {
        framing: MiddlewareBodyFraming::RawBytes,
        source_id: 9,
        eof: false,
        terminal: true,
    };
    assert_eq!(
        serde_json::to_value(metadata).unwrap(),
        json!({"framing":"raw_bytes","source_id":9,"eof":false,"terminal":true})
    );

    let encoded = MiddlewareBodyFrame::new(vec![0, 255, 10], true).encode();
    assert_eq!(
        &encoded[..14],
        b"GMB1\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01"
    );
    let decoded = MiddlewareBodyFrame::decode(&encoded).unwrap();
    assert_eq!(decoded.payload, vec![0, 255, 10]);
    assert!(decoded.terminal);
    assert_eq!(decoded.source_id(), 0);
    assert_eq!(decoded.disposition(), MiddlewareBodyDisposition::Standalone);
    assert!(MiddlewareBodyFrame::decode(b"GMB1\x06bad").is_err());
    assert!(MiddlewareBodyFrame::decode(b"GMB").is_err());
}
