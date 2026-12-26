//! 视频直传的账号绑定、工具限制、上传确认和交付测试

use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures::StreamExt;
use gateway_core::{
    account::{
        AccountModelAccess, AccountModelAccessMode, GroupPermissions, OpaqueProviderData,
        ProviderAccountId, ProviderAccountStore as _,
    },
    engine::{
        AttemptContext, ModelRequestId, RequestAttemptContext,
        provider::{Provider as _, ProviderRequest},
    },
    error::{ProviderError, ProviderErrorKind},
    lifecycle::CancellationToken,
    operation::{Operation, ProviderHttpMethod, ProviderHttpRequest, RawHttpPayload},
    policy::ClientApiKeyId,
    routing::{
        AccountGroupId, ClientRoutingScope, FrozenAccountScope, ProviderKind, RoutingGroupSnapshot,
        RuntimeAccount, RuntimeAccountDirectory,
    },
};
use provider_openai::CodexProvider;
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, header, method, path},
};

use super::super::contract::{
    context_for_request, context_for_scope, create_account, planned_provider_endpoint_request,
    provider_with_affinity_and_base_url_and_leases, provider_with_base_url,
};
use crate::support::{MemoryAccountStore, MemorySessionAffinity, TestLeaseCoordinator};

pub(super) const FIRST: &str = "acct_provider_contract";
pub(super) const SECOND: &str = "acct_scope_new";
pub(super) const KEY: &str = "key_video";
pub(super) const FILE: &str = "file_test";

fn attempt(key: &str, cancel: CancellationToken) -> AttemptContext {
    context_for_request(
        RequestAttemptContext::new(
            ModelRequestId::new("req_video_test").unwrap(),
            ClientApiKeyId::new(key).unwrap(),
        ),
        cancel,
    )
}

// 账号只允许文本模型，绑定分组同时设置黑名单
pub(in crate::provider) fn restricted_attempt(permissions: GroupPermissions) -> AttemptContext {
    let group = AccountGroupId::new("grp_00000000000000000000000000000001").unwrap();
    let provider = ProviderKind::new("openai").unwrap();
    let account = RuntimeAccount::new(provider.clone(), [group.clone()].into()).with_model_access(
        AccountModelAccess::new(AccountModelAccessMode::Allowlist, vec!["text-only".into()])
            .unwrap(),
    );
    let directory =
        RuntimeAccountDirectory::new([(ProviderAccountId::new(FIRST).unwrap(), account)].into())
            .with_group_model_access(
                [(
                    group.clone(),
                    AccountModelAccess::new(
                        AccountModelAccessMode::Denylist,
                        vec!["blocked".into()],
                    )
                    .unwrap(),
                )]
                .into(),
            );
    let scope = FrozenAccountScope::new(
        Arc::new(directory),
        ClientRoutingScope::restricted(
            vec![RoutingGroupSnapshot::new(group.clone(), "Media".to_owned())],
            [group].into(),
            [provider].into(),
        )
        .unwrap(),
    )
    .with_permissions(permissions);
    context_for_scope(
        RequestAttemptContext::new(
            ModelRequestId::new("req_media_permissions").unwrap(),
            ClientApiKeyId::new(KEY).unwrap(),
        ),
        CancellationToken::new(),
        Arc::new(scope),
    )
}

pub(in crate::provider) fn profiled_attempt(
    provider: &CodexProvider,
    config: Value,
) -> AttemptContext {
    let config = OpaqueProviderData::new(config.as_object().unwrap().clone());
    let profile = provider.resolve_request_profile(&config).unwrap();
    context_for_request(
        RequestAttemptContext::new(
            ModelRequestId::new("req_profile").unwrap(),
            ClientApiKeyId::new(KEY).unwrap(),
        )
        .with_request_profile(Some(profile)),
        CancellationToken::new(),
    )
}

const INCOMING: &[(&str, &str)] = &[
    ("user-agent", "codex-mcp-client/0.174.0"),
    ("originator", "external"),
    ("version", "0.176.0"),
    ("x-client-extension", "one"),
    ("x-client-extension", "two"),
    ("authorization", "Bearer downstream"),
    ("cookie", "downstream=1"),
    ("chatgpt-account-id", "other"),
    ("x-codex-installation-id", "foreign"),
    ("mcp-session-id", "foreign"),
    ("mcp-protocol-version", "foreign"),
    ("last-event-id", "foreign"),
    ("x-openai-product-sku", "foreign"),
    ("x-codex-turn-state", "foreign"),
    ("x-cpr-route", "foreign"),
    ("thread-id", "client-thread"),
];

fn check_forwarded_headers(req: &wiremock::Request) {
    let headers = &req.headers;
    assert_eq!(headers["authorization"], format!("Bearer at-{FIRST}"));
    assert_eq!(headers["chatgpt-account-id"], format!("chatgpt-{FIRST}"));
    for name in [
        "cookie",
        "x-codex-installation-id",
        "mcp-session-id",
        "last-event-id",
        "x-codex-turn-state",
        "x-cpr-route",
    ] {
        assert!(!headers.contains_key(name), "{name}");
    }
    assert_ne!(headers["thread-id"], "client-thread");
    assert_eq!(
        headers
            .get_all("x-client-extension")
            .iter()
            .collect::<Vec<_>>(),
        ["one", "two"]
    );
}

pub(in crate::provider) fn request(endpoint: &str, body: Value) -> ProviderRequest {
    raw_request(endpoint, Bytes::from(body.to_string()))
}

fn raw_request(endpoint: &str, body: Bytes) -> ProviderRequest {
    raw_request_with_headers(endpoint, body, &[])
}

fn raw_request_with_headers(
    endpoint: &str,
    body: Bytes,
    headers: &[(&str, &str)],
) -> ProviderRequest {
    let mut context = serde_json::Map::new();
    if !headers.is_empty() {
        context.insert(
            "opaque_request_headers".into(),
            headers
                .iter()
                .map(|(name, value)| json!([name, STANDARD.encode(value)]))
                .collect(),
        );
    }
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

pub(super) fn confirm() -> ProviderRequest {
    request("video-uploaded", json!({}))
}

pub(in crate::provider) fn call(name: &str, arguments: Value) -> ProviderRequest {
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

pub(in crate::provider) async fn send(
    provider: &Arc<CodexProvider>,
    request: ProviderRequest,
    key: &str,
) -> Result<Value, ProviderError> {
    send_with_context(provider, request, attempt(key, CancellationToken::new())).await
}

pub(in crate::provider) async fn send_with_context(
    provider: &Arc<CodexProvider>,
    request: ProviderRequest,
    context: AttemptContext,
) -> Result<Value, ProviderError> {
    let bytes = send_raw(provider, request, context).await?;
    Ok(serde_json::from_slice(&bytes).unwrap())
}

async fn send_raw(
    provider: &Arc<CodexProvider>,
    request: ProviderRequest,
    context: AttemptContext,
) -> Result<Bytes, ProviderError> {
    let mut stream = provider.clone().execute(request, context).await?;
    let mut response = None;
    while let Some(event) = stream.next().await {
        if let Some(bytes) = event?
            .into_parts()
            .1
            .and_then(|wire| wire.into_raw_json_body())
        {
            response = Some(bytes);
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

// 两个付费账号均有上游资格，只有分组不同
fn split_attempt() -> AttemptContext {
    let provider = ProviderKind::new("openai").unwrap();
    let video = AccountGroupId::new("grp_00000000000000000000000000000001").unwrap();
    let sound = AccountGroupId::new("grp_00000000000000000000000000000002").unwrap();
    let member = |id: &str, group: &AccountGroupId| {
        (
            ProviderAccountId::new(id).unwrap(),
            RuntimeAccount::new(provider.clone(), [group.clone()].into()),
        )
    };
    let directory =
        RuntimeAccountDirectory::new([member(FIRST, &video), member(SECOND, &sound)].into())
            .with_group_permissions(
                [
                    (
                        video.clone(),
                        GroupPermissions {
                            sound: false,
                            live: false,
                            ..Default::default()
                        },
                    ),
                    (
                        sound.clone(),
                        GroupPermissions {
                            video_understanding: false,
                            image_generation: false,
                            ..Default::default()
                        },
                    ),
                ]
                .into(),
            );
    let scope = FrozenAccountScope::new(
        Arc::new(directory),
        ClientRoutingScope::restricted(
            vec![
                RoutingGroupSnapshot::new(video.clone(), "Video".to_owned()),
                RoutingGroupSnapshot::new(sound.clone(), "Sound".to_owned()),
            ],
            [video, sound].into(),
            [provider].into(),
        )
        .unwrap(),
    );
    context_for_scope(
        RequestAttemptContext::new(
            ModelRequestId::new("req_split_media").unwrap(),
            ClientApiKeyId::new(KEY).unwrap(),
        ),
        CancellationToken::new(),
        Arc::new(scope),
    )
}

#[tokio::test]
async fn split_groups_discover_only_tools_from_the_authorized_owner() {
    for available in [[FIRST, SECOND].as_slice(), &[FIRST], &[SECOND]] {
        let store = Arc::new(MemoryAccountStore::default());
        let server = MockServer::start().await;
        super::handshake(&server).await;
        let provider = provider_with_base_url(&store, server.uri());
        for &id in available {
            create_account(&store, id).await;
            let response = json!({
                "jsonrpc":"2.0","id":1,"result":{"tools":[
                    {"name":"video_understanding.get_metadata","description":id,"inputSchema":{"type":"object"}},
                    {"name":"sound.generate_audio","description":id,"inputSchema":{"type":"object"}}
                ]}
            });
            Mock::given(method("POST"))
                .and(path("/ps/mcp"))
                .and(header("authorization", format!("Bearer at-{id}")))
                .and(body_partial_json(json!({"method":"tools/list"})))
                .respond_with(ResponseTemplate::new(200).set_body_json(response))
                .expect(1)
                .mount(&server)
                .await;
        }
        let reply = send_with_context(
            &provider,
            request(
                "video-mcp",
                json!({
                    "jsonrpc":"2.0","method":"tools/list","id":"split"
                }),
            ),
            split_attempt(),
        )
        .await
        .unwrap();
        assert_eq!(reply["id"], "split");
        let tools = reply["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), available.len());
        for (name, owner) in [
            ("video_understanding.get_metadata", FIRST),
            ("sound.generate_audio", SECOND),
        ] {
            let tool = tools.iter().find(|tool| tool["name"] == name);
            assert_eq!(tool.is_some(), available.contains(&owner));
            if let Some(tool) = tool {
                assert_eq!(tool["description"], owner);
            }
        }
    }
}

#[tokio::test]
async fn split_groups_never_borrow_another_groups_account() {
    let store = Arc::new(MemoryAccountStore::default());
    let server = MockServer::start().await;
    let provider = provider_with_base_url(&store, server.uri());
    let sound = || {
        call(
            "sound.generate_audio",
            json!({"seconds":1,"caption":{"description":"rain"}}),
        )
    };
    let upload = || {
        request(
            "video-files",
            json!({
                "file_name":"state.dat","file_size":100,"use_case":"codex",
                "codex_connector_id":"connector_openai_audiogen","codex_action_name":"extend_audio"
            }),
        )
    };
    let live = || super::super::live::live_request_with_headers(Vec::new());
    create_account(&store, FIRST).await;
    for req in [sound(), upload(), live()] {
        let error = provider
            .clone()
            .execute(req, split_attempt())
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    }
    create_account(&store, SECOND).await;
    for (req, owner) in [
        (sound(), SECOND),
        (upload(), SECOND),
        (live(), SECOND),
        (create(), FIRST),
    ] {
        let stream = provider
            .clone()
            .execute(req, split_attempt())
            .await
            .unwrap();
        assert_eq!(stream.metadata().provider_account_id().as_str(), owner);
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn media_permissions_cover_upload_confirmation_and_direct_calls() {
    let (provider, _, upstream) = setup(Arc::default()).await;
    let denied = GroupPermissions {
        sound: false,
        video_understanding: false,
        ..Default::default()
    };
    for (request, code) in [
        (create(), "video_understanding_disabled"),
        (confirm(), "video_understanding_disabled"),
        (view(), "video_understanding_disabled"),
        (
            request(
                "video-files",
                json!({"codex_connector_id":"connector_openai_audiogen","file_name":"state.dat"}),
            ),
            "sound_disabled",
        ),
        (
            call("sound.list_voices", json!({"source":"voicecaster"})),
            "sound_disabled",
        ),
    ] {
        let err = send_with_context(&provider, request, restricted_attempt(denied))
            .await
            .unwrap_err();
        assert_eq!(
            gateway_core::error::GatewayError::from_provider(&err).client_error_code(),
            Some(code)
        );
    }
    // 无模型工具放行不影响上传指定的模型与文件绑定模型
    for (req, kind) in [
        (
            request("video-files", json!({"codex_model":"blocked"})),
            ProviderErrorKind::RequestPolicyDenied,
        ),
        (create(), ProviderErrorKind::NoEligibleAccount),
        (confirm(), ProviderErrorKind::NoEligibleAccount),
    ] {
        assert_eq!(
            send_with_context(&provider, req, restricted_attempt(Default::default()))
                .await
                .unwrap_err()
                .kind(),
            kind
        );
    }
    assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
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
                    json!({"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-11-25"}}),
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
        // 服务端请求与客户端请求可使用相同的 ID
        "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"elicitation/create\",\"params\":{\"mode\":\"url\",\"message\":\"Confirm\",\"url\":\"https://example.test/confirm\",\"elicitationId\":\"confirm\"}}\n\n",
        "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"content\":[]}}\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/ps/mcp"))
        .and(header("mcp-session-id", "session-a"))
        .and(body_partial_json(
            json!({"jsonrpc":"2.0","id":7,"result":{"action":"cancel"}}),
        ))
        .respond_with(ResponseTemplate::new(202))
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/ps/mcp"))
        .and(header("mcp-session-id", "session-a"))
        .and(header("mcp-protocol-version", "2025-11-25"))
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
    assert_eq!(
        send(&provider, view(), KEY).await.unwrap(),
        json!({"jsonrpc":"2.0","id":7,"result":{"content":[]}})
    );
    store
        .set_enabled(&ProviderAccountId::new(FIRST).unwrap(), false)
        .await
        .unwrap();
    assert!(send(&provider, view(), KEY).await.is_err());
    let calls = upstream.received_requests().await.unwrap();
    assert_eq!(calls.len(), 8);
    let init = calls[3].body_json::<Value>().unwrap();
    assert_eq!(init["jsonrpc"], "2.0");
    assert_eq!(init["id"], 0);
    assert_eq!(init["params"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        calls[4].body_json::<Value>().unwrap(),
        json!({
            "jsonrpc":"2.0","method":"notifications/initialized"
        })
    );
    // 选定版本沿用到 initialized、工具、交互回复和会话释放
    assert!(!calls[3].headers.contains_key("mcp-protocol-version"));
    for req in &calls[4..] {
        assert_eq!(req.headers["mcp-protocol-version"], "2025-11-25");
    }
    let info = &init["params"]["clientInfo"];
    assert_eq!(info["name"], "codex-mcp-client");
    assert_eq!(info["title"], "Codex");
    assert_eq!(
        init["params"]["capabilities"],
        json!({"elicitation":{"form":{},"url":{}}})
    );
    for req in calls {
        assert!(!req.headers.contains_key("version"));
        assert!(!req.headers.contains_key("x-codex-installation-id"));
        if req.url.path() == "/ps/mcp" {
            assert_eq!(
                req.headers["user-agent"],
                format!("codex-mcp-client/{}", info["version"].as_str().unwrap())
            );
            assert_eq!(req.headers["x-openai-product-sku"], "codex");
            assert!(req.headers.contains_key("originator"));
        } else {
            assert!(!req.headers.contains_key("user-agent"));
            assert!(!req.headers.contains_key("originator"));
        }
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
async fn video_discovery_is_scoped_to_the_lease_and_keeps_tool_definitions() {
    let store = Arc::new(MemoryAccountStore::default());
    create_account(&store, FIRST).await;
    let upstream = MockServer::start().await;
    let provider = provider_with_base_url(&store, upstream.uri());
    let info = json!({"name":"test-runtime","version":"1.2.3"});
    let schema = json!({"type":"object","additionalProperties":false,
        "properties":{"source_ref":{"type":"string"},"fps":{"type":"number","maximum":30},
            "extension":{"$ref":"#/$defs/Bounds"}},
        "$defs":{"Bounds":{"type":"integer","minimum":1}},"required":["source_ref"]
    });
    let metadata = json!({
        "name":"video_understanding.get_metadata",
        "inputSchema":{"type":"object","properties":{"path":{"type":"object"}},"required":["path"]},
        "_meta":{"connector_id":"connector_openai_video_tool","openai/fileParams":["path"]}
    });
    let view = json!({
        "name":"video_understanding.video_view",
        "inputSchema":schema,
        "_meta":{"connector_id":"connector_openai_video_tool","extension":{"sample":true}}
    });
    Mock::given(method("POST"))
        .and(path("/ps/mcp"))
        .and(body_partial_json(json!({"method":"initialize","id":0})))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("mcp-session-id", "scoped")
                .set_body_json(json!({"jsonrpc":"2.0","id":0,"result":{
                    "serverInfo":info,"protocolVersion":"2025-11-25","capabilities":{"tools":{}}
                }})),
        )
        .expect(2)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/ps/mcp"))
        .and(body_partial_json(
            json!({"method":"notifications/initialized"}),
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(2)
        .mount(&upstream)
        .await;
    for (id, page) in [
        (
            1,
            json!({"tools":[metadata,{"name":"other.tool","inputSchema":{"type":"object"}}],
            "nextCursor":"private-page","_meta":{"private":true}}),
        ),
        (2, json!({"tools":[metadata,view]})),
    ] {
        Mock::given(method("POST"))
            .and(path("/ps/mcp"))
            .and(body_partial_json(json!({"method":"tools/list","id":id})))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc":"2.0","id":id,"result":page})),
            )
            .expect(1)
            .mount(&upstream)
            .await;
    }
    Mock::given(method("DELETE"))
        .and(path("/ps/mcp"))
        .and(header("mcp-session-id", "scoped"))
        .respond_with(ResponseTemplate::new(204))
        .expect(2)
        .mount(&upstream)
        .await;
    let init = send_with_context(&provider, request("video-mcp",json!({"jsonrpc":"2.0","method":"initialize","id":"client",
        "params":{"clientInfo":{"name":"caller","version":"1"},"protocolVersion":"2025-06-18","capabilities":{}}})), restricted_attempt(Default::default())).await.unwrap();
    assert_eq!(init["id"], "client");
    assert_eq!(init["result"]["serverInfo"], info);
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    let list = send(
        &provider,
        request(
            "video-mcp",
            json!({"jsonrpc":"2.0","method":"tools/list","id":u64::MAX}),
        ),
        KEY,
    )
    .await
    .unwrap();
    assert_eq!(
        list,
        json!({"jsonrpc":"2.0","id":u64::MAX,"result":{"tools":[metadata,view]}})
    );
    let calls = upstream.received_requests().await.unwrap();
    for req in &calls {
        assert_eq!(req.headers["authorization"], format!("Bearer at-{FIRST}"));
        if req.body.is_empty() || req.body_json::<Value>().unwrap()["method"] != "initialize" {
            assert_eq!(req.headers["mcp-session-id"], "scoped");
            assert_eq!(req.headers["mcp-protocol-version"], "2025-11-25");
        } else {
            assert!(!req.headers.contains_key("mcp-session-id"));
            assert_eq!(
                req.body_json::<Value>().unwrap()["params"]["clientInfo"]["name"],
                "codex-mcp-client"
            );
        }
    }
    let pages = calls
        .iter()
        .filter_map(|req| req.body_json::<Value>().ok())
        .filter(|msg| msg["method"] == "tools/list")
        .collect::<Vec<_>>();
    assert!(pages[0]["params"].get("cursor").is_none());
    assert_eq!(pages[1]["params"]["cursor"], "private-page");
}

#[tokio::test]
async fn api_key_accounts_cannot_create_video_files_or_discover_tools() {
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
    for operation in [
        create(),
        call(
            "sound.generate_audio",
            json!({"caption":{"description":"rain"},"seconds":1}),
        ),
        request(
            "video-mcp",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize"}),
        ),
        request(
            "video-mcp",
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        ),
    ] {
        assert_eq!(
            send(&provider, operation, KEY).await.unwrap_err().kind(),
            ProviderErrorKind::NoEligibleAccount
        );
    }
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
            send_with_context(
                &provider,
                raw_request_with_headers(endpoint, Bytes::from_static(wire), INCOMING),
                profiled_attempt(&provider, json!({"mode":"passthrough"}))
            )
            .await
            .unwrap(),
            response
        );
    }
    let calls = upstream.received_requests().await.unwrap();
    assert_eq!(calls[0].body, create);
    assert_eq!(calls[1].body, confirm);
    for req in calls {
        check_forwarded_headers(&req);
        assert!(!req.headers.contains_key("mcp-protocol-version"));
        assert!(!req.headers.contains_key("x-openai-product-sku"));
        assert_eq!(req.headers["user-agent"], "codex-mcp-client/0.174.0");
        assert_eq!(req.headers["originator"], "external");
        assert_eq!(req.headers["version"], "0.176.0");
    }
}

async fn confirmed_video() -> (Arc<CodexProvider>, MockServer) {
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
    (provider, upstream)
}

#[tokio::test]
async fn incompatible_mcp_handshake_closes_session_before_sending_a_tool() {
    let (provider, upstream) = confirmed_video().await;
    Mock::given(method("POST"))
        .and(path("/ps/mcp"))
        .and(body_partial_json(json!({"method":"initialize"})))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("mcp-session-id", "unsupported")
                .set_body_json(json!({"jsonrpc":"2.0","id":0,"result":{
                    "protocolVersion":"2026-07-28","capabilities":{},
                    "serverInfo":{"name":"upstream","version":"1"}
                }})),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/ps/mcp"))
        .and(header("mcp-session-id", "unsupported"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&upstream)
        .await;
    assert_eq!(
        send(&provider, view(), KEY).await.unwrap_err().kind(),
        ProviderErrorKind::Protocol
    );
    // 创建、确认、握手、释放，不发送 initialized 或工具调用
    assert_eq!(upstream.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn mcp_preserves_large_request_ids_and_the_matching_raw_error() {
    let (provider, upstream) = confirmed_video().await;
    let handshake = r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"upstream","version":"1"}}}"#;
    let error = r#"{ "jsonrpc":"2.0","id":18446744073709551615, "error":{"code":-32000,"message":"failed","data":{"extra":1.00}}, "extension":"\u0041" }"#;
    let events = format!(
        "data: {}\n\ndata: {error}\n\n",
        json!({"jsonrpc":"2.0","id":u64::MAX.to_string(),"result":{}})
    );
    for (matcher, response) in [
        (
            json!({"method":"initialize"}),
            ResponseTemplate::new(200)
                .set_body_raw(format!("data: {handshake}\n\n"), "text/event-stream"),
        ),
        (
            json!({"method":"notifications/initialized"}),
            ResponseTemplate::new(202),
        ),
        (
            json!({"method":"tools/call","id":u64::MAX}),
            ResponseTemplate::new(200).set_body_raw(events, "text/event-stream"),
        ),
    ] {
        Mock::given(method("POST"))
            .and(path("/ps/mcp"))
            .and(body_partial_json(matcher))
            .respond_with(response)
            .expect(1)
            .mount(&upstream)
            .await;
    }
    let request = request(
        "video-mcp",
        json!({
            "jsonrpc":"2.0","id":u64::MAX,"method":"tools/call",
            "params":{"name":"video_understanding.video_view","arguments":{"source_ref":"sediment://file_test"}}
        }),
    );
    let response = send_raw(&provider, request, attempt(KEY, CancellationToken::new()))
        .await
        .unwrap();
    assert_eq!(response, error.as_bytes());
}

#[tokio::test]
async fn video_tools_preserve_extensions_without_trusting_client_routing() {
    let (provider, upstream) = confirmed_video().await;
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
    for (tool, wire, config, version, originator) in [
        (
            "get_metadata",
            metadata,
            json!({"mode":"custom","userAgent":"custom-agent","originator":"custom","codexVersion":"0.177.0"}),
            "0.177.0",
            "custom",
        ),
        (
            "video_view",
            view,
            json!({"mode":"passthrough"}),
            "0.174.0",
            "external",
        ),
    ] {
        let passthrough = config["mode"] == "passthrough";
        let request =
            raw_request_with_headers("video-mcp", Bytes::from_static(wire.as_bytes()), INCOMING);
        let reply = send_with_context(&provider, request, profiled_attempt(&provider, config))
            .await
            .unwrap();
        assert_eq!(reply["result"]["extension"], "kept");
        let calls = upstream.received_requests().await.unwrap();
        let rpc = &calls[calls.len() - 3..];
        let init = rpc[0].body_json::<Value>().unwrap();
        assert_eq!(init["params"]["clientInfo"]["version"], version);
        assert!(!rpc[0].headers.contains_key("mcp-protocol-version"));
        assert_eq!(rpc[2].headers["mcp-protocol-version"], "2025-06-18");
        for req in rpc {
            check_forwarded_headers(req);
            assert_eq!(
                req.headers["user-agent"],
                format!("codex-mcp-client/{version}")
            );
            assert_eq!(req.headers["originator"], originator);
            assert_eq!(req.headers["x-openai-product-sku"], "codex");
            assert_eq!(
                req.headers.get("version").map(|v| v.to_str().unwrap()),
                passthrough.then_some("0.176.0")
            );
        }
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
