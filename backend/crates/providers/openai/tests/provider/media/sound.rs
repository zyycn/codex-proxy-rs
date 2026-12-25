//! Sound 直调白名单、公共音色、任务归属与生成重放边界

use std::{sync::Arc, time::Duration};

use gateway_core::error::ProviderErrorKind;
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{body_partial_json, method, path},
};

use super::{
    super::contract::{
        context_with_session_ttl, create_account, provider_with_affinity_and_base_url_and_leases,
        provider_with_base_url,
    },
    files::{
        FILE, FIRST, KEY, SECOND, call, confirm, request, restricted_attempt, send,
        send_with_context,
    },
};
use crate::support::{MemoryAccountStore, MemorySessionAffinity};

const TASK: &str = "ag_0123456789abcdef0123456789abcdef";
const OTHER: &str = "audiogen_0123456789abcdef0123456789abcdef";

pub(in crate::provider) async fn handshake(server: &MockServer) {
    for (name, reply) in [
        (
            "initialize",
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18"}
            })),
        ),
        ("notifications/initialized", ResponseTemplate::new(202)),
    ] {
        Mock::given(method("POST"))
            .and(path("/ps/mcp"))
            .and(body_partial_json(json!({"method":name})))
            .respond_with(reply)
            .mount(server)
            .await;
    }
}

fn tool(name: &str) -> wiremock::MockBuilder {
    Mock::given(method("POST"))
        .and(path("/ps/mcp"))
        .and(body_partial_json(
            json!({"method":"tools/call","params":{"name":name}}),
        ))
}

fn text_reply(id: i64, body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":body.to_string()}]}
    }))
}

#[tokio::test]
async fn direct_calls_never_grant_personal_or_unlisted_access() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, FIRST).await;
    let server = MockServer::start().await;
    let provider = provider_with_base_url(&store, server.uri());
    for (name, args) in [
        ("sound.create_voice", json!({})),
        ("sound.list_generations", json!({})),
        ("sound.list_voices", json!({})),
        ("sound.list_voices", json!({"source":"personal"})),
        (
            "sound.list_voices",
            json!({"source":"voicecaster","after":"private"}),
        ),
        ("sound.get_voice", json!({})),
        ("sound.extend_audio", json!({})),
        (
            "sound.extend_audio",
            json!({"voice_id":"voice_public","source_state":{"file_id":FILE,"download_url":"url"}}),
        ),
        ("sound.generate_audio", json!({"voice_id":"voice_private"})),
        ("sound.get_audio_result", json!({"task_id":TASK})),
        ("sound.generate_audio", json!({"retry_task_id":TASK})),
        (
            "sound.extend_audio",
            json!({"voice_id":"voice_public","retry_task_id":TASK}),
        ),
        ("sound.future_tool", json!({})),
        ("other.list_members", json!({})),
    ] {
        assert_eq!(
            send(&provider, call(name, args), KEY)
                .await
                .unwrap_err()
                .kind(),
            ProviderErrorKind::InvalidRequest,
            "{name}"
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn voice_access_checks_the_current_public_catalog_even_for_direct_calls() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, FIRST).await;
    let server = MockServer::start().await;
    handshake(&server).await;
    tool("sound.list_voices")
        .and(body_partial_json(
            json!({"params":{"arguments":{"source":"voicecaster"}}}),
        ))
        .respond_with(|req: &Request| {
            let body: Value = req.body_json().unwrap();
            text_reply(
                body["id"].as_i64().unwrap(),
                json!({"source":"voicecaster","voices":[{"voice_id":"voice_public"}]}),
            )
        })
        .expect(5)
        .mount(&server)
        .await;
    let provider = provider_with_base_url(&store, server.uri());
    send(
        &provider,
        call("sound.list_voices", json!({"source":"voicecaster"})),
        KEY,
    )
    .await
    .unwrap();
    for name in ["sound.get_voice", "sound.extend_audio"] {
        tool(name)
            .and(body_partial_json(
                json!({"params":{"arguments":{"voice_id":"voice_public"}}}),
            ))
            .respond_with(text_reply(7, json!({"voice_id":"voice_public"})))
            .expect(1)
            .mount(&server)
            .await;
        let err = send(
            &provider,
            call(name, json!({"voice_id":"voice_private"})),
            KEY,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), ProviderErrorKind::InvalidRequest);
        send(
            &provider,
            call(name, json!({"voice_id":"voice_public"})),
            KEY,
        )
        .await
        .unwrap();
    }
    for req in server.received_requests().await.unwrap() {
        let body: Value = req.body_json().unwrap();
        if body["method"] != "tools/call" {
            continue;
        }
        let params = &body["params"];
        assert_ne!(params["arguments"]["voice_id"], "voice_private");
        let action = params["name"]
            .as_str()
            .unwrap()
            .strip_prefix("sound.")
            .unwrap();
        assert_eq!(
            params["_meta"]["_codex_apps"]["resource_uri"],
            format!("/connector_openai_audiogen/implicit_link::connector_openai_audiogen/{action}")
        );
    }
}

#[tokio::test]
async fn pending_task_and_retry_follow_the_creator_until_expiry() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, FIRST).await;
    let server = MockServer::start().await;
    handshake(&server).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let instance = || {
        provider_with_affinity_and_base_url_and_leases(
            &store,
            affinity.clone(),
            server.uri(),
            Arc::default(),
        )
    };
    tool("sound.generate_audio")
        .and(body_partial_json(
            json!({"params":{"arguments":{"extension":true}}}),
        ))
        .respond_with(text_reply(7, json!({"task_id":TASK,"status":"pending"})))
        .expect(2)
        .mount(&server)
        .await;
    tool("sound.get_audio_result")
        .respond_with(text_reply(7, json!({"status":"done"})))
        .expect(1)
        .mount(&server)
        .await;
    let mut args = json!({"caption":{"description":"rain"},"seconds":1,"extension":true});
    let initial = Duration::from_hours(2);
    let renewed = Duration::from_hours(5);
    send_with_context(
        &instance(),
        call("sound.generate_audio", args.clone()),
        context_with_session_ttl(initial),
    )
    .await
    .unwrap();
    assert_eq!(affinity.resource_ttls(), vec![initial]);
    let provider = instance();
    create_account(&store, SECOND).await;
    args["retry_task_id"] = json!(TASK);
    let poll = || call("sound.get_audio_result", json!({"task_id":TASK}));
    let retry = || call("sound.generate_audio", args.clone());
    for req in [poll(), retry()] {
        assert_eq!(
            send(&provider, req, "key_other").await.unwrap_err().kind(),
            ProviderErrorKind::InvalidRequest
        );
    }
    assert_eq!(affinity.resource_ttls(), vec![initial]);
    send_with_context(&provider, retry(), context_with_session_ttl(renewed))
        .await
        .unwrap();
    assert_eq!(affinity.resource_ttls(), vec![renewed]);
    send_with_context(&provider, poll(), context_with_session_ttl(initial))
        .await
        .unwrap();
    assert_eq!(affinity.resource_ttls(), vec![initial]);
    affinity.expire_resources();
    assert_eq!(
        send_with_context(&provider, poll(), context_with_session_ttl(initial))
            .await
            .unwrap_err()
            .kind(),
        ProviderErrorKind::InvalidRequest
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 9);
    for req in requests {
        assert_eq!(
            req.headers["chatgpt-account-id"],
            format!("chatgpt-{FIRST}")
        );
    }
}

fn audio_links() -> [Value; 2] {
    let audio = json!({
        "type":"resource_link","name":"rain.wav","uri":"sediment://file_audio",
        "mimeType":"audio/wav","_meta":{"openai/downloadUrl":"https://storage.test/audio"}
    });
    let state = json!({
        "type":"resource_link","name":"rain.dat","uri":"sediment://file_state",
        "mimeType":"application/octet-stream","_meta":{"openai/downloadUrl":"https://storage.test/state"}
    });
    [audio, state]
}

#[tokio::test]
async fn completed_audio_binds_only_the_task_label_returned_with_resources() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, FIRST).await;
    let server = MockServer::start().await;
    handshake(&server).await;
    let provider = provider_with_base_url(&store, server.uri());
    let [audio, state] = audio_links();
    let label = json!({"type":"text","text":format!("Task ID: {OTHER}")});
    let poll = || call("sound.get_audio_result", json!({"task_id":OTHER}));
    let generate = || {
        call(
            "sound.generate_audio",
            json!({"caption":{"description":"rain"},"seconds":1}),
        )
    };
    for invalid in [
        json!({"isError":true,"content":[audio, state, label]}),
        json!({"content":[label]}),
        json!({"content":[audio,state,{"type":"text","text":format!("Unknown Task ID: {OTHER}")}]}),
        json!({"content":[audio,state,{"type":"text","text":format!("Task ID: {OTHER} extra")}]}),
        json!({"content":[audio,state,label,{"type":"text","text":format!("Task ID: {TASK}")}]}),
    ] {
        tool("sound.generate_audio")
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc":"2.0","id":7,"result":invalid
            })))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        send(&provider, generate(), KEY).await.unwrap();
        assert_eq!(
            send(&provider, poll(), KEY).await.unwrap_err().kind(),
            ProviderErrorKind::InvalidRequest
        );
    }
    let result = json!({"content":[audio,state,label],"structuredContent":null,"isError":false});
    for name in ["sound.generate_audio", "sound.get_audio_result"] {
        tool(name)
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc":"2.0","id":7,"result":result
            })))
            .expect(1)
            .mount(&server)
            .await;
    }
    assert_eq!(
        send_with_context(
            &provider,
            generate(),
            restricted_attempt(Default::default())
        )
        .await
        .unwrap()["result"],
        result
    );
    assert_eq!(
        send(&provider, poll(), "key_other")
            .await
            .unwrap_err()
            .kind(),
        ProviderErrorKind::InvalidRequest
    );
    assert_eq!(
        send_with_context(&provider, poll(), restricted_attempt(Default::default()))
            .await
            .unwrap()["result"],
        result
    );
}

#[tokio::test]
async fn extension_requires_the_confirmed_file_url_and_binds_its_new_task() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, FIRST).await;
    let server = MockServer::start().await;
    handshake(&server).await;
    let provider = provider_with_base_url(&store, server.uri());
    let url = "https://storage.test/state";
    for (route, result) in [
        (
            "/files",
            json!({"file_id":FILE,"upload_url":"https://storage.test/upload"}),
        ),
        (
            "/files/file_test/uploaded",
            json!({"status":"success","download_url":url}),
        ),
    ] {
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(result))
            .expect(1)
            .mount(&server)
            .await;
    }
    let sound_only = || {
        restricted_attempt(gateway_core::account::GroupPermissions {
            video_understanding: false,
            ..Default::default()
        })
    };
    send_with_context(
        &provider,
        request(
            "video-files",
            json!({
                "file_name":"state.dat","file_size":100,"use_case":"codex",
                "codex_connector_id":"connector_openai_audiogen","codex_action_name":"extend_audio"
            }),
        ),
        sound_only(),
    )
    .await
    .unwrap();
    let extend = |url: &str| {
        call(
            "sound.extend_audio",
            json!({"source_state":{"file_id":FILE,"download_url":url},"seconds":1,"caption":{"description":"rain"}}),
        )
    };
    assert_eq!(
        send(&provider, extend(url), KEY).await.unwrap_err().kind(),
        ProviderErrorKind::InvalidRequest
    );
    let revoked = restricted_attempt(gateway_core::account::GroupPermissions {
        sound: false,
        ..Default::default()
    });
    let err = send_with_context(&provider, confirm(), revoked)
        .await
        .unwrap_err();
    assert_eq!(
        gateway_core::error::GatewayError::from_provider(&err).client_error_code(),
        Some("sound_disabled")
    );
    send_with_context(&provider, confirm(), sound_only())
        .await
        .unwrap();
    create_account(&store, SECOND).await;
    for (url, key) in [(url, "key_other"), ("https://other.test/state", KEY)] {
        assert_eq!(
            send(&provider, extend(url), key).await.unwrap_err().kind(),
            ProviderErrorKind::InvalidRequest
        );
    }
    let [audio, state] = audio_links();
    tool("sound.extend_audio")
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc":"2.0","id":7,"result":{"content":[
                audio, state,
                {"type":"text","text":"Append only the extension clip."},
                {"type":"text","text":format!("Task ID: {OTHER}")}
            ]}
        })))
        .expect(1)
        .mount(&server)
        .await;
    tool("sound.get_audio_result")
        .respond_with(text_reply(7, json!({"status":"done"})))
        .expect(1)
        .mount(&server)
        .await;
    send_with_context(&provider, extend(url), sound_only())
        .await
        .unwrap();
    send(
        &provider,
        call("sound.get_audio_result", json!({"task_id":OTHER})),
        KEY,
    )
    .await
    .unwrap();
    for req in server.received_requests().await.unwrap() {
        assert_eq!(
            req.headers["chatgpt-account-id"],
            format!("chatgpt-{FIRST}")
        );
    }
}

#[tokio::test]
async fn tool_errors_cannot_grant_task_access_and_generation_is_not_replayed() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, FIRST).await;
    let server = MockServer::start().await;
    handshake(&server).await;
    let provider = provider_with_base_url(&store, server.uri());
    tool("sound.generate_audio")
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc":"2.0","id":7,"result":{"isError":true,"structuredContent":{"task_id":TASK}}
        })))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    let generate = || {
        call(
            "sound.generate_audio",
            json!({"caption":{"description":"rain"},"seconds":1}),
        )
    };
    assert_eq!(
        send(&provider, generate(), KEY).await.unwrap()["result"]["isError"],
        true
    );
    assert_eq!(
        send(
            &provider,
            call("sound.get_audio_result", json!({"task_id":TASK})),
            KEY
        )
        .await
        .unwrap_err()
        .kind(),
        ProviderErrorKind::InvalidRequest
    );
    tool("sound.generate_audio")
        .respond_with(ResponseTemplate::new(502))
        .expect(1)
        .mount(&server)
        .await;
    let err = send(&provider, generate(), KEY).await.unwrap_err();
    assert!(err.retry_is_prohibited(), "{err:?}");
}

#[tokio::test]
async fn unexpected_private_catalog_blocks_both_discovery_and_voice_lookup() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, FIRST).await;
    let server = MockServer::start().await;
    handshake(&server).await;
    let provider = provider_with_base_url(&store, server.uri());
    tool("sound.list_voices")
        .respond_with(|req: &Request| {
            let body: Value = req.body_json().unwrap();
            text_reply(
                body["id"].as_i64().unwrap(),
                json!({"source":"personal","voices":[{"voice_id":"voice_private"}]}),
            )
        })
        .expect(2)
        .mount(&server)
        .await;
    for operation in [
        call("sound.list_voices", json!({"source":"voicecaster"})),
        call("sound.get_voice", json!({"voice_id":"voice_private"})),
    ] {
        let error = send(&provider, operation, KEY).await.unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Protocol);
        assert!(error.retry_is_prohibited());
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 6);
}
