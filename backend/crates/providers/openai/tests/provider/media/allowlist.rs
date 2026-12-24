//! 真实上游目录分页与工具准入共用白名单

use std::sync::Arc;

use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, method, path},
};

use super::{
    super::contract::{create_account, provider_with_base_url},
    files::{FIRST, KEY},
    handshake, request, send,
};
use crate::support::MemoryAccountStore;

#[tokio::test]
async fn paginated_discovery_keeps_only_allowed_tools_and_restricts_public_voices() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, FIRST).await;
    let server = MockServer::start().await;
    handshake(&server).await;
    let names = [
        "video_understanding.get_metadata",
        "video_understanding.video_view",
        "sound.generate_audio",
        "sound.get_audio_result",
        "sound.extend_audio",
        "sound.get_voice",
        "sound.list_voices",
    ];
    let first = json!({"nextCursor":"more","tools":[
        {"name":"sound.get_voice","inputSchema":{"type":"object"},"_meta":{"connector_id":"other"}},
        {"name":"sound.create_voice","inputSchema":{"type":"object"}},
        {"name":"sound.list_generations","inputSchema":{"type":"object"}},
        {"name":"sound.future_tool","inputSchema":{"type":"object"},"annotations":{"destructiveHint":false}}
    ]});
    let mut tools: Vec<_> = names
        .iter()
        .map(|name| json!({"name":name,"inputSchema":{"type":"object"}}))
        .collect();
    tools[6]["inputSchema"]["properties"] = json!({"source":{"type":"string","default":"personal","enum":["voicecaster","personal"]},"after":{"type":"string"},"limit":{"type":"number"}});
    tools[6]["_meta"] = json!({"connector_id":"connector_openai_audiogen"});
    tools.push(tools[3].clone());
    for (id, page) in [(1, first), (2, json!({"tools":tools}))] {
        Mock::given(method("POST"))
            .and(path("/ps/mcp"))
            .and(body_partial_json(json!({"method":"tools/list","id":id})))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc":"2.0","id":id,"result":page})),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    let provider = provider_with_base_url(&store, server.uri());
    let reply = send(
        &provider,
        request(
            "video-mcp",
            json!({"jsonrpc":"2.0","id":"caller","method":"tools/list"}),
        ),
        KEY,
    )
    .await
    .unwrap();
    let list = reply["result"]["tools"].as_array().unwrap();
    assert_eq!(
        list.iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        names
    );
    let schema = &list[6]["inputSchema"];
    assert_eq!(schema["required"], json!(["source"]));
    assert_eq!(
        schema["properties"],
        json!({"source":{"type":"string","enum":["voicecaster"]}})
    );
    assert_eq!(
        list[6]["_meta"]["connector_id"],
        "connector_openai_audiogen"
    );
}
