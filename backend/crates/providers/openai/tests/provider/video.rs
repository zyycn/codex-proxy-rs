//! 视频直传的账号绑定、工具限制、上传确认和交付测试

use std::sync::Arc;

use bytes::Bytes;
use futures::StreamExt;
use gateway_core::{
    account::{ProviderAccountId, ProviderAccountStore as _},
    engine::{
        AttemptContext, ModelRequestId, RequestAttemptContext,
        provider::{Provider as _, ProviderRequest},
    },
    error::{ProviderError, ProviderErrorKind},
    lifecycle::CancellationToken,
    operation::{Operation, ProviderHttpMethod, ProviderHttpRequest, RawHttpPayload},
    policy::ClientApiKeyId,
    routing::ProviderKind,
};
use provider_openai::CodexProvider;
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, header, method, path},
};

use super::contract::{
    context_for_request, create_account, planned_provider_endpoint_request,
    provider_with_affinity_and_base_url_and_leases, provider_with_base_url,
};
use crate::support::{MemoryAccountStore, MemorySessionAffinity, TestLeaseCoordinator};

const FIRST: &str = "acct_provider_contract";
const SECOND: &str = "acct_scope_new";
const KEY: &str = "key_video";
const FILE: &str = "file_test";

fn attempt(key: &str, cancel: CancellationToken) -> AttemptContext {
    context_for_request(
        RequestAttemptContext::new(
            ModelRequestId::new("req_video_test").unwrap(),
            ClientApiKeyId::new(key).unwrap(),
        ),
        cancel,
    )
}

fn request(endpoint: &str, body: Value) -> ProviderRequest {
    raw_request(endpoint, Bytes::from(body.to_string()))
}

fn raw_request(endpoint: &str, body: Bytes) -> ProviderRequest {
    let mut context = serde_json::Map::new();
    if endpoint == "video-uploaded" {
        context.insert("file_id".to_owned(), json!(FILE));
    }
    context.insert(
        "session_id".to_owned(),
        json!(if endpoint == "video-files" {
            "session-owner"
        } else {
            "session-other"
        }),
    );
    let payload = RawHttpPayload::new("openai", body)
        .unwrap()
        .with_context(context);
    planned_provider_endpoint_request(
        "openai",
        Operation::ProviderHttp(
            ProviderHttpRequest::new(
                endpoint,
                ProviderHttpMethod::Post,
                None,
                Vec::new(),
                payload,
            )
            .unwrap(),
        ),
    )
}

fn create() -> ProviderRequest {
    request(
        "video-files",
        json!({"use_case":"codex","file_name":"clip.mp4","file_size":100,"codex_model":"gpt-6.3-astra"}),
    )
}

fn confirm() -> ProviderRequest {
    request("video-uploaded", json!({}))
}

fn call(name: &str, arguments: Value) -> ProviderRequest {
    request(
        "video-mcp",
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{
            "name":name,"arguments":arguments,"_meta":{"_codex_apps":{"resource_uri":"/other/tool"}}
        }}),
    )
}

fn view() -> ProviderRequest {
    call(
        "video_understanding.video_view",
        json!({"source_ref":"sediment://file_test","modalities":["frames","audio"]}),
    )
}

async fn send(
    provider: &Arc<CodexProvider>,
    request: ProviderRequest,
    key: &str,
) -> Result<Value, ProviderError> {
    let mut stream = provider
        .clone()
        .execute(request, attempt(key, CancellationToken::new()))
        .await?;
    let mut response = None;
    while let Some(event) = stream.next().await {
        if let Some(bytes) = event?
            .into_parts()
            .1
            .and_then(|wire| wire.into_raw_json_body())
        {
            response = Some(serde_json::from_slice(&bytes).unwrap());
        }
    }
    Ok(response.expect("JSON response"))
}

async fn setup(
    leases: Arc<TestLeaseCoordinator>,
) -> (Arc<CodexProvider>, Arc<MemoryAccountStore>, MockServer) {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, FIRST).await;
    let upstream = MockServer::start().await;
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::new(MemorySessionAffinity::default()),
        upstream.uri(),
        leases,
    );
    let created = json!({
        "file_id":FILE, "upload_url":"https://storage.test/blob",
        "upload_headers":{"x-version":"1"}
    });
    Mock::given(method("POST"))
        .and(path("/files"))
        .and(header("authorization", format!("Bearer at-{FIRST}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(created))
        .expect(1)
        .mount(&upstream)
        .await;
    let response = send(&provider, create(), KEY).await.unwrap();
    assert_eq!(response["upload_headers"]["x-version"], "1");
    create_account(&store, SECOND).await;
    (provider, store, upstream)
}

#[tokio::test]
async fn confirmed_file_follows_one_account_and_limits_mcp_to_its_owner() {
    let (provider, store, upstream) = setup(Arc::default()).await;
    Mock::given(method("POST"))
        .and(path("/files/file_test/uploaded"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status":"retry"})))
        .up_to_n_times(1)
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/files/file_test/uploaded"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"status":"success","download_url":"https://storage.test/file"}),
            ),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    assert!(send(&provider, confirm(), "key_other").await.is_err());
    assert_eq!(
        send(&provider, confirm(), KEY).await.unwrap()["status"],
        "retry"
    );
    assert!(send(&provider, view(), KEY).await.is_err());
    assert_eq!(
        send(&provider, confirm(), KEY).await.unwrap()["status"],
        "success"
    );
    assert!(send(&provider, view(), "key_other").await.is_err());
    for blocked in [
        call(
            "video_understanding.get_metadata",
            json!({"path":{"file_id":FILE,"download_url":"https://other.test/file"}}),
        ),
        call(
            "unrelated.tool",
            json!({"source_ref":"sediment://file_test"}),
        ),
        call(
            "video_understanding.video_view",
            json!({"source_ref":"sediment://file_other"}),
        ),
        request("video-mcp", json!([{"method":"tools/call"}])),
    ] {
        assert_eq!(
            send(&provider, blocked, KEY).await.unwrap_err().kind(),
            ProviderErrorKind::InvalidRequest
        );
    }
    Mock::given(method("POST"))
        .and(path("/ps/mcp"))
        .and(body_partial_json(json!({"method":"initialize"})))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("mcp-session-id", "session-a")
                .set_body_json(
                    json!({"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18"}}),
                ),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/ps/mcp"))
        .and(body_partial_json(
            json!({"method":"notifications/initialized"}),
        ))
        .and(header("mcp-session-id", "session-a"))
        .respond_with(ResponseTemplate::new(202))
        .expect(1)
        .mount(&upstream)
        .await;
    let tool = json!({
        "method":"tools/call",
        "params":{
            "name":"video_understanding.video_view",
            "arguments":{"source_ref":"sediment://file_test","modalities":["frames","audio"]},
            "_meta":{"_codex_apps":{
                "resource_uri":"/connector_openai_video_tool/implicit_link::connector_openai_video_tool/video_view"
            }}
        }
    });
    let sse = concat!(
        "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n",
        "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"content\":[]}}\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/ps/mcp"))
        .and(header("mcp-session-id", "session-a"))
        .and(header("mcp-protocol-version", "2025-06-18"))
        .and(body_partial_json(tool))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/ps/mcp"))
        .and(header("mcp-session-id", "session-a"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&upstream)
        .await;
    assert_eq!(send(&provider, view(), KEY).await.unwrap()["id"], 7);
    store
        .set_enabled(&ProviderAccountId::new(FIRST).unwrap(), false)
        .await
        .unwrap();
    assert!(send(&provider, view(), KEY).await.is_err());
    let calls = upstream.received_requests().await.unwrap();
    assert_eq!(calls.len(), 7);
    for req in calls {
        assert_eq!(req.headers["authorization"], format!("Bearer at-{FIRST}"));
        assert_eq!(
            req.headers["chatgpt-account-id"],
            format!("chatgpt-{FIRST}")
        );
    }
}

#[tokio::test]
async fn file_confirmation_never_uses_spare_capacity_on_another_account() {
    let leases = Arc::new(TestLeaseCoordinator::default());
    let (provider, _, upstream) = setup(leases.clone()).await;
    leases
        .busy_accounts
        .lock()
        .unwrap()
        .insert(ProviderAccountId::new(FIRST).unwrap());
    let result = provider
        .clone()
        .execute(confirm(), attempt(KEY, CancellationToken::new()))
        .await;
    assert!(result.is_err());
    leases.busy_accounts.lock().unwrap().clear();
    let cancel = CancellationToken::new();
    let mut stream = provider
        .clone()
        .execute(confirm(), attempt(KEY, cancel.clone()))
        .await
        .unwrap();
    assert_eq!(stream.metadata().provider_account_id().as_str(), FIRST);
    cancel.cancel();
    assert_eq!(
        stream.next().await.unwrap().unwrap_err().kind(),
        ProviderErrorKind::Cancelled
    );
    drop(stream);
    let stream = provider
        .clone()
        .execute(confirm(), attempt(KEY, CancellationToken::new()))
        .await
        .unwrap();
    assert_eq!(stream.metadata().provider_account_id().as_str(), FIRST);
    assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn video_creation_observes_session_binding_and_scopes_thread_identity() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, FIRST).await;
    let upstream = MockServer::start().await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        affinity.clone(),
        upstream.uri(),
        Arc::default(),
    );
    let prepared = provider
        .clone()
        .execute(create(), attempt(KEY, CancellationToken::new()))
        .await
        .unwrap();
    drop(prepared);
    let root = affinity.lookup_keys()[0].clone();
    create_account(&store, SECOND).await;
    affinity.seed_binding(
        &ProviderKind::new("openai").unwrap(),
        &root,
        ProviderAccountId::new(SECOND).unwrap(),
    );
    Mock::given(method("POST"))
        .and(path("/files"))
        .and(header("authorization", format!("Bearer at-{SECOND}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "file_id":FILE, "upload_url":"https://storage.test/blob"
        })))
        .expect(1)
        .mount(&upstream)
        .await;
    let original = r#"{ "file_name":"clip.mp4", "use_case":"codex", "file_size":10,
        "codex_thread_id":"child-thread", "codex_model":"gpt-6.3-astra",
        "extension":{"id": "child-thread", "other":1.00} }"#;
    let child = raw_request("video-files", Bytes::from_static(original.as_bytes()));
    send(&provider, child, KEY).await.unwrap();
    assert!(affinity.lookup_keys().iter().all(|key| key == &root));
    let calls = upstream.received_requests().await.unwrap();
    let body: Value = calls[0].body_json().unwrap();
    let scoped = body["codex_thread_id"].as_str().unwrap();
    assert!(!scoped.is_empty() && scoped != "child-thread");
    assert_eq!(
        calls[0].body,
        original.replacen("child-thread", scoped, 1).as_bytes()
    );
}

#[tokio::test]
async fn api_key_accounts_cannot_create_video_files() {
    let store = Arc::new(MemoryAccountStore::default());
    let upstream = MockServer::start().await;
    store
        .seed_api_key(
            FIRST,
            upstream.uri(),
            provider_openai::credential::ResponsesTransport::Http,
        )
        .await;
    let provider = provider_with_base_url(&store, upstream.uri());
    assert_eq!(
        send(&provider, create(), KEY).await.unwrap_err().kind(),
        ProviderErrorKind::NoEligibleAccount
    );
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn file_binding_survives_provider_recreation_and_expiry_blocks_late_confirmation() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, FIRST).await;
    let upstream = MockServer::start().await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let instance = || {
        provider_with_affinity_and_base_url_and_leases(
            &store,
            affinity.clone(),
            upstream.uri(),
            Arc::default(),
        )
    };
    Mock::given(method("POST"))
        .and(path("/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"file_id":FILE,"upload_url":"https://storage.test/blob"})),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/files/file_test/uploaded"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"status":"success","download_url":"https://storage.test/file"}),
            ),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    let ttl = attempt(KEY, CancellationToken::new())
        .account_selection_policy()
        .session_affinity_ttl();
    send(&instance(), create(), KEY).await.unwrap();
    assert_eq!(affinity.resource_ttls(), vec![ttl]);
    send(&instance(), confirm(), KEY).await.unwrap();
    let provider = instance();
    let mut pending = provider
        .clone()
        .execute(confirm(), attempt(KEY, CancellationToken::new()))
        .await
        .unwrap();
    let prepared = provider
        .clone()
        .execute(view(), attempt(KEY, CancellationToken::new()))
        .await
        .unwrap();
    drop(prepared);
    affinity.expire_resources();
    assert_eq!(
        pending.next().await.unwrap().unwrap_err().kind(),
        ProviderErrorKind::InvalidRequest
    );
    assert!(send(&provider, view(), KEY).await.is_err());
    assert_eq!(upstream.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn duplicate_file_id_cannot_change_ownership_or_return_an_upload_url() {
    let accounts = Arc::new(MemoryAccountStore::default());
    create_account(&accounts, FIRST).await;
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/files"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "file_id":FILE,"upload_url":"https://storage.test/blob"
        })))
        .expect(2)
        .mount(&upstream)
        .await;
    let provider = provider_with_base_url(&accounts, upstream.uri());
    send(&provider, create(), KEY).await.unwrap();

    let other = "key_video_other";
    let mut stream = provider
        .clone()
        .execute(create(), attempt(other, CancellationToken::new()))
        .await
        .unwrap();
    let error = stream.next().await.unwrap().unwrap_err();
    assert_eq!(
        error.kind(),
        ProviderErrorKind::ProviderInfrastructureUnavailable
    );
    assert_eq!(
        error.send_state(),
        gateway_core::upstream::UpstreamSendState::Sent
    );
    drop(stream);
    assert_eq!(
        send(&provider, confirm(), other).await.unwrap_err().kind(),
        ProviderErrorKind::InvalidRequest
    );
    let _original = provider
        .clone()
        .execute(confirm(), attempt(KEY, CancellationToken::new()))
        .await
        .unwrap();
    upstream.verify().await;
}

#[tokio::test]
async fn file_endpoints_preserve_business_fields_and_enforce_connector_scope() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, FIRST).await;
    let upstream = MockServer::start().await;
    let provider = provider_with_base_url(&store, upstream.uri());
    let create = br#"{ "file_name": "v.mp4", "file_size": 536870913, "use_case":"codex",
        "codex_model":"gpt-6.3-astra","extension":{"precision":1.00, "items":[null,true]} }"#;
    let confirm = br#"{ "extension": {"value":"keep", "items":[3,2,1]} }"#;
    for (field, value) in [
        ("codex_connector_id", "other_connector"),
        ("codex_action_name", "other_tool"),
    ] {
        let mut body = json!({"file_name":"clip.mp4","file_size":100,"use_case":"codex"});
        body[field] = json!(value);
        assert_eq!(
            send(&provider, request("video-files", body), KEY)
                .await
                .unwrap_err()
                .kind(),
            ProviderErrorKind::InvalidRequest
        );
    }
    assert!(upstream.received_requests().await.unwrap().is_empty());
    let created = json!({"file_id":FILE,"upload_url":"https://storage.test/blob","extension":1});
    let confirmed =
        json!({"status":"success","download_url":"https://storage.test/file","extension":[false]});
    for (endpoint, url, wire, response) in [
        ("video-files", "/files", create.as_slice(), created),
        (
            "video-uploaded",
            "/files/file_test/uploaded",
            confirm.as_slice(),
            confirmed,
        ),
    ] {
        Mock::given(method("POST"))
            .and(path(url))
            .respond_with(ResponseTemplate::new(200).set_body_json(&response))
            .expect(1)
            .mount(&upstream)
            .await;
        assert_eq!(
            send(
                &provider,
                raw_request(endpoint, Bytes::from_static(wire)),
                KEY
            )
            .await
            .unwrap(),
            response
        );
    }
    let calls = upstream.received_requests().await.unwrap();
    assert_eq!(calls[0].body, create);
    assert_eq!(calls[1].body, confirm);
}

#[tokio::test]
async fn video_tools_preserve_extensions_without_trusting_client_routing() {
    let (provider, _, upstream) = setup(Arc::default()).await;
    Mock::given(method("POST"))
        .and(path("/files/file_test/uploaded"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"status":"success","download_url":"https://storage.test/file"}),
            ),
        )
        .mount(&upstream)
        .await;
    send(&provider, confirm(), KEY).await.unwrap();
    for (rpc, response) in [
        (
            "initialize",
            ResponseTemplate::new(200).set_body_json(
                json!({"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18"}}),
            ),
        ),
        ("notifications/initialized", ResponseTemplate::new(202)),
        (
            "tools/call",
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc":"2.0","id":7,"result":{"extension":"kept"}})),
        ),
    ] {
        Mock::given(method("POST"))
            .and(path("/ps/mcp"))
            .and(body_partial_json(json!({"method":rpc})))
            .respond_with(response)
            .expect(2)
            .mount(&upstream)
            .await;
    }
    // 分别覆盖补入和替换 _meta，其他内容需逐字节保留
    let metadata = r#"{ "jsonrpc":"2.0","id":7,"method":"tools/call","extension":true,
        "params":{ "name":"video_understanding.get_metadata",
        "arguments":{ "path":{"file_id":"file_test","download_url":"https://storage.test/file","extra":"\u0041"}, "extra":true },"extra":1.00 }}"#;
    let view = r#"{ "jsonrpc":"2.0","id":7,"method":"tools/call","extension":true,
        "params":{"name":"video_understanding.video_view",
        "_meta":{"progressToken":"p","threadId":"0194ca1b-74b0-7311-a712-6a373c1a37de","windowId":"0194ca1b-74b0-7311-a712-6a373c1a37de:2","_codex_apps":{"resource_uri":"/wrong","call_id":"client-call"}},
        "arguments":{"source_ref":"sediment://file_test", "extra":[null,1.00,"\u0061"]} }}"#;
    // 拒绝有歧义的路由字段，避免网关和上游引用不同资源
    let ambiguous = view.replace(
        r#""source_ref":"#,
        r#""source_ref":"sediment://file_other","source_ref":"#,
    );
    assert_eq!(
        send(&provider, raw_request("video-mcp", ambiguous.into()), KEY)
            .await
            .unwrap_err()
            .kind(),
        ProviderErrorKind::InvalidRequest
    );
    for (tool, wire) in [("get_metadata", metadata), ("video_view", view)] {
        let request = raw_request("video-mcp", Bytes::from_static(wire.as_bytes()));
        let reply = send(&provider, request, KEY).await.unwrap();
        assert_eq!(reply["result"]["extension"], "kept");
        let calls = upstream.received_requests().await.unwrap();
        let raw = std::str::from_utf8(&calls.last().unwrap().body).unwrap();
        let actual: Value = serde_json::from_str(raw).unwrap();
        let meta = &actual["params"]["_meta"];
        assert_eq!(
            meta["_codex_apps"]["resource_uri"],
            format!(
                "/connector_openai_video_tool/implicit_link::connector_openai_video_tool/{tool}"
            )
        );
        assert_ne!(
            meta["_codex_apps"]["call_id"].as_str().unwrap(),
            "client-call"
        );
        let original: Value = serde_json::from_str(wire).unwrap();
        if let Some(input_meta) = original["params"].get("_meta") {
            assert_eq!(meta["progressToken"], "p");
            let scoped = meta["threadId"].as_str().unwrap();
            assert_ne!(scoped, input_meta["threadId"]);
            assert_eq!(meta["windowId"], format!("{scoped}:2"));
            assert_eq!(
                raw.replace(&meta.to_string(), &input_meta.to_string()),
                wire
            );
        } else {
            assert_eq!(raw.replace(&format!(r#","_meta":{meta}"#), ""), wire);
        }
    }
}
