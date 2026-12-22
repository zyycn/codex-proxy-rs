//! 视频 MCP 的协议版本协商和本地握手互通测试

use gateway_protocol::openai::mcp;
use rmcp::model::{InitializeResult, JsonRpcResponse, ProtocolVersion};
use serde_json::json;

#[test]
fn discovery_uses_the_negotiated_server_identity_and_only_advertises_video_tools() {
    let upstream = json!({"jsonrpc":"2.0","id":0,"result":{
        "protocolVersion":"2025-11-25",
        "serverInfo":{"name":"fixture-server","version":"2.4","title":"Example"},
        "capabilities":{"tools":{"listChanged":true},"resources":{"subscribe":true}},
        "instructions":"account-level instructions","_meta":{"private":true}
    }});
    let response =
        mcp::initialize_reply(&json!("caller"), &serde_json::to_vec(&upstream).unwrap()).unwrap();
    assert_eq!(response["id"], "caller");
    assert_eq!(
        response["result"]["serverInfo"],
        upstream["result"]["serverInfo"]
    );
    assert_eq!(
        response["result"]["capabilities"],
        json!({"tools":{"listChanged":false}})
    );
    assert!(response["result"].get("instructions").is_none());
    assert!(response["result"].get("_meta").is_none());
    let reply: JsonRpcResponse<InitializeResult> = serde_json::from_value(response).unwrap();
    assert_eq!(reply.result.protocol_version, ProtocolVersion::V_2025_11_25);
}

#[test]
fn missing_video_tools_are_not_invented_or_replaced_by_other_connectors() {
    let mut tools = mcp::VideoTools::default();
    let page = json!({"jsonrpc":"2.0","id":1,"result":{"tools":[
        {"name":"other_connector.video_view","inputSchema":{"type":"object"}},
        {"name":"video_understanding.video_tool_info","inputSchema":{"type":"object"}}
    ]}});
    assert_eq!(
        tools
            .read_page(&serde_json::to_vec(&page).unwrap())
            .unwrap(),
        None
    );
    assert_eq!(
        tools.into_reply(&json!(u64::MAX)),
        json!({
            "jsonrpc":"2.0","id":u64::MAX,"result":{"tools":[]}
        })
    );
}

#[test]
fn video_negotiates_only_known_versions_with_an_initialize_handshake() {
    for (version, supported) in [
        ("2024-11-05", true),
        ("2025-03-26", true),
        ("2025-06-18", true),
        ("2025-11-25", true),
        ("2026-07-28", false),
        ("2025-01-01", false),
    ] {
        let response = json!({"jsonrpc":"2.0","id":0,"result":{"protocolVersion":version}});
        assert_eq!(
            mcp::negotiated_version(&serde_json::to_vec(&response).unwrap()).as_deref(),
            supported.then_some(version),
            "{version}"
        );
    }
}
