//! 验证上游请求的大正文往返与响应事件预算保持独立

use gateway_plugin_sdk::call::{
    model::{ExecutionEvent, MAX_EXECUTION_PAYLOAD_BYTES, WireEvent, WirePayload},
    upstream_adapter::{UpstreamAdapterEvent, UpstreamAdapterRequest},
};
use serde_json::json;

fn request() -> UpstreamAdapterRequest {
    serde_json::from_value(json!({
        "adapter_id":"example", "provider":"openai", "upstream_model":"fixture",
        "client_key_id":"key", "account_id":"account", "credential_revision":1,
        "protocol":"openai", "client_transport":"http_json", "fast_mode":"default",
        "headers":[["x-fixture","YWI="]], "continuation":null,
        "request_elapsed_ms":0
    }))
    .unwrap()
}

#[test]
fn large_request_preserves_bytes_and_rejects_malformed_lengths() {
    let body = (0..MAX_EXECUTION_PAYLOAD_BYTES + 1)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    let encoded = request().encode(body.clone()).unwrap();
    let (decoded, actual) = UpstreamAdapterRequest::decode(&encoded).unwrap();
    assert_eq!(actual, body);
    assert_eq!(decoded.headers, request().headers);
    assert!(UpstreamAdapterRequest::decode(&encoded[..encoded.len() - 1]).is_err());
    let mut corrupted = encoded;
    corrupted[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(UpstreamAdapterRequest::decode(&corrupted).is_err());
}

#[test]
fn unset_provider_cost_preserves_adapter_event_metadata() {
    let bytes = UpstreamAdapterEvent::new(ExecutionEvent::default())
        .encode()
        .unwrap();
    let length = u32::from_be_bytes(bytes[4..8].try_into().unwrap()) as usize;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes[12..12 + length]).unwrap(),
        json!({"observation":null,"continuation":null,"failure":null})
    );
    let mut event = UpstreamAdapterEvent::decode(&bytes).unwrap();
    assert!(event.cost_usd.is_none());
    event.cost_usd = Some("0.0000001234".into());
    let decoded = UpstreamAdapterEvent::decode(&event.encode().unwrap()).unwrap();
    assert_eq!(decoded.cost_usd.as_deref(), Some("0.0000001234"));
}

#[test]
fn large_requests_do_not_expand_response_event_budget() {
    let event = ExecutionEvent {
        wire: Some(WireEvent {
            protocol: "openai".into(),
            payload: WirePayload::RawBody {
                body: vec![b'x'; MAX_EXECUTION_PAYLOAD_BYTES],
            },
        }),
        ..Default::default()
    };
    assert!(event.encode().is_err());
}
