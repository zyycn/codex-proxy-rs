//! 出站候选目标和可信归属的独立 wire 合同

use gateway_plugin_sdk::call::middleware::outbound::{CallHead, RequestHead, Target};
use serde_json::json;

#[test]
fn outbound_websocket_head_keeps_duplicate_header_bytes() {
    let head: RequestHead = serde_json::from_value(json!({
        "target":{"kind":"websocket","uri":"wss://example.test/"},
        "headers":[{"name":"x-value","value":"gA=="},{"name":"x-value","value":"/w=="}]
    }))
    .unwrap();
    assert!(matches!(head.target, Target::WebSocket { .. }));
    assert_eq!(
        head.headers
            .iter()
            .map(|header| header.value.clone())
            .collect::<Vec<_>>(),
        vec![vec![128], vec![255]]
    );
}

#[test]
fn outbound_return_cannot_replace_host_metadata() {
    let mut request = json!({
        "target":{"kind":"http","method":"POST","uri":"https://example.test/"},
        "headers":[]
    });
    assert!(serde_json::from_value::<RequestHead>(request.clone()).is_ok());
    assert!(serde_json::from_value::<CallHead>(json!({"request":request,"metadata":{}})).is_err());
    request["metadata"] = json!({"account_id":"forged"});
    assert!(serde_json::from_value::<RequestHead>(request).is_err());
}
