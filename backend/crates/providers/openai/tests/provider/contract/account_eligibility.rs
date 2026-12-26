//! Images、Sound 与 Live 的账号资格、混合池、亲和和失败换号回归

use super::*;
use gateway_core::account::{AccountAffinity, ProviderAccountUpdate};
use wiremock::matchers::path_regex;

const PLUS: &str = "acct_provider_contract";
const FREE: [&str; 3] = ["acct_scope_new", "acct_scope_old", "acct_scope_same"];

pub(super) async fn oauth_account(store: &MemoryAccountStore, id: &str, plan: Option<&str>) {
    let mut verified_account = profile(&format!("chatgpt-{id}"));
    verified_account.plan_type = plan.map(str::to_owned);
    store
        .seed_oauth_credential(ImportCodexOAuthCredential {
            account_id: id.to_owned(),
            name: id.to_owned(),
            secret: secret(&format!("at-{id}")),
            verified_account,
            next_refresh_at: Some(Utc::now() + chrono::Duration::minutes(30)),
            enabled: true,
        })
        .await;
}

fn image(kind: ImageRequestKind, body: Value) -> Operation {
    Operation::GenerateImage(ImageRequest::from_raw_json(
        kind,
        RawJsonPayload::new("openai", Bytes::from(serde_json::to_vec(&body).unwrap())).unwrap(),
    ))
}

fn plan_restricted_requests(body: Value) -> [ProviderRequest; 3] {
    let headers = body
        .get("session_id")
        .and_then(Value::as_str)
        .map(|session| {
            gateway_core::operation::ProviderHttpHeader::new(
                "session-id",
                Bytes::copy_from_slice(session.as_bytes()),
            )
        })
        .into_iter()
        .collect();
    [
        planned_provider_endpoint_request(
            "openai",
            image(ImageRequestKind::Generation, body.clone()),
        ),
        planned_provider_endpoint_request("openai", image(ImageRequestKind::Edit, body)),
        super::super::live::live_request_with_headers(headers),
    ]
}

fn selection_attempt(
    accounts: AccountAttemptContext,
    affinity: AccountAffinity,
    index: u32,
) -> AttemptContext {
    AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new("req_account_eligibility").unwrap(),
            ClientApiKeyId::new("key_openai_contract").unwrap(),
        ),
        NonZeroU32::new(index).unwrap(),
        SystemTime::now() + Duration::from_secs(30),
        account_policy().with_account_affinity(affinity),
        accounts.with_account_scope(contract_account_scope()),
        None,
        CancellationToken::new(),
    )
}

#[tokio::test]
async fn images_and_live_use_plus_in_a_pool_with_higher_weight_free_accounts() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("chatgpt-account-id", format!("chatgpt-{PLUS}")))
        .and(path_regex("/codex/images/.*"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":[]})))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/codex/realtime/calls"))
        .and(header("chatgpt-account-id", format!("chatgpt-{PLUS}")))
        .respond_with(
            ResponseTemplate::new(201)
                .insert_header("location", "/v1/live/call_eligibility")
                .insert_header("content-type", "application/sdp")
                .set_body_string("v=0\r\n"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let store = Arc::new(MemoryAccountStore::default());
    oauth_account(&store, PLUS, Some("plus")).await;
    for id in FREE {
        oauth_account(&store, id, Some("free")).await;
        store.set_scheduling(id, None, AccountWeight::new(100).unwrap());
    }
    let leases = Arc::new(TestLeaseCoordinator::default());
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::default(),
        server.uri(),
        leases.clone(),
    );
    for request in plan_restricted_requests(json!({"model":"gpt-image-2","prompt":"test"})) {
        let mut stream = provider
            .clone()
            .execute(
                request,
                context("req_plus_endpoints", CancellationToken::new()),
            )
            .await
            .unwrap();
        assert_eq!(stream.metadata().provider_account_id().as_str(), PLUS);
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    }
    assert!(
        leases
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.account_id().as_str() == PLUS)
    );
}

#[tokio::test]
async fn images_and_live_never_fall_back_to_free_when_plus_is_excluded_or_free_is_pinned() {
    let server = MockServer::start().await;
    let store = Arc::new(MemoryAccountStore::default());
    oauth_account(&store, PLUS, Some("plus")).await;
    oauth_account(&store, FREE[0], Some("free")).await;
    let leases = Arc::new(TestLeaseCoordinator::default());
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::default(),
        server.uri(),
        leases.clone(),
    );
    let requests = plan_restricted_requests(json!({"model":"gpt-image-2"}))
        .into_iter()
        .chain(
            [ImageRequestKind::Generation, ImageRequestKind::Edit].map(|kind| {
                planned_provider_endpoint_request("openai", image(kind, json!({"prompt":"test"})))
            }),
        );
    for request in requests {
        for (required, excluded) in [
            (
                Some(ProviderAccountId::new(FREE[0]).unwrap()),
                BTreeSet::new(),
            ),
            (
                None,
                BTreeSet::from([ProviderAccountId::new(PLUS).unwrap()]),
            ),
        ] {
            for index in [1, 2] {
                let error = provider
                    .clone()
                    .execute(
                        request.clone(),
                        selection_attempt(
                            AccountAttemptContext::new(excluded.clone(), required.clone(), None),
                            AccountAffinity::Strict,
                            index,
                        ),
                    )
                    .await
                    .err()
                    .expect("Free must remain ineligible for Images and Live");
                assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
                assert_eq!(error.send_state(), UpstreamSendState::NotSent);
            }
        }
    }
    assert!(leases.requests.lock().unwrap().is_empty());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn images_and_live_escape_free_session_bindings_while_search_remains_available() {
    for mode in [AccountAffinity::Strict, AccountAffinity::Preferred] {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryAccountStore::default());
        oauth_account(&store, PLUS, Some("plus")).await;
        oauth_account(&store, FREE[0], Some("free")).await;
        store.set_scheduling(FREE[0], None, AccountWeight::new(100).unwrap());
        let affinity = Arc::new(MemorySessionAffinity::default());
        let provider = provider_with_affinity_and_base_url(&store, affinity.clone(), server.uri());
        let search = Operation::Search(StandaloneSearchRequest::from_raw_json(
            RawJsonPayload::new(
                "openai",
                Bytes::from_static(br#"{"id":"plan-session","commands":{}}"#),
            )
            .unwrap(),
        ));
        let stream = provider
            .clone()
            .execute(
                planned_provider_endpoint_request("openai", search),
                selection_attempt(
                    AccountAttemptContext::new(BTreeSet::new(), None, None),
                    mode,
                    1,
                ),
            )
            .await
            .unwrap();
        assert_eq!(stream.metadata().provider_account_id().as_str(), FREE[0]);
        drop(stream);
        assert_eq!(affinity.binding_count(), 1);
        for request in plan_restricted_requests(json!({
            "model":"gpt-image-2", "session_id":"plan-session"
        })) {
            let key = affinity.lookup_keys()[0].clone();
            affinity.seed_binding(
                &ProviderKind::new("openai").unwrap(),
                &key,
                ProviderAccountId::new(FREE[0]).unwrap(),
            );
            let stream = provider
                .clone()
                .execute(
                    request,
                    selection_attempt(
                        AccountAttemptContext::new(BTreeSet::new(), None, None),
                        mode,
                        1,
                    ),
                )
                .await
                .unwrap();
            assert_eq!(stream.metadata().provider_account_id().as_str(), PLUS);
            drop(stream);
            assert_eq!(affinity.binding_count(), 1);
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn plan_eligibility_tracks_account_updates_without_affecting_text() {
    let server = MockServer::start().await;
    let store = Arc::new(MemoryAccountStore::default());
    oauth_account(&store, PLUS, Some("free")).await;
    let provider = provider_with_base_url(&store, server.uri());
    drop(
        provider
            .clone()
            .execute(
                planned_request("openai", generate_operation()),
                context("req_free_text", CancellationToken::new()),
            )
            .await
            .expect("Free can still use Responses"),
    );
    for plan in [
        Some("free"),
        Some(" FrEe "),
        Some("plus"),
        Some("free"),
        None,
        Some("future-plan"),
    ] {
        store
            .update_account(ProviderAccountUpdate {
                account_id: ProviderAccountId::new(PLUS).unwrap(),
                name: PLUS.to_owned(),
                email: None,
                plan_type: plan.map(str::to_owned),
            })
            .await
            .unwrap();
        for request in plan_restricted_requests(json!({"model":"gpt-image-2"})) {
            let result = provider
                .clone()
                .execute(
                    request,
                    context("req_plan_change", CancellationToken::new()),
                )
                .await;
            if matches!(plan, Some("free" | " FrEe ")) {
                let error = result.err().expect("Free must be excluded");
                assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
                assert_eq!(error.send_state(), UpstreamSendState::NotSent);
            } else {
                drop(result.expect("unknown plans are not inferred to be Free"));
            }
        }
    }
}

#[tokio::test]
async fn api_key_images_bypass_chatgpt_plan_but_live_requires_oauth() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":[]})))
        .expect(2)
        .mount(&server)
        .await;
    let store = Arc::new(MemoryAccountStore::default());
    store
        .seed_api_key(
            PLUS,
            server.uri(),
            provider_openai::credential::ResponsesTransport::Http,
        )
        .await;
    store
        .update_account(ProviderAccountUpdate {
            account_id: ProviderAccountId::new(PLUS).unwrap(),
            name: PLUS.to_owned(),
            email: None,
            plan_type: Some("free".to_owned()),
        })
        .await
        .unwrap();
    let provider = provider_with_base_url(&store, server.uri());
    let error = provider
        .clone()
        .execute(
            super::super::live::live_request_with_headers(Vec::new()),
            context("req_api_key_live", CancellationToken::new()),
        )
        .await
        .err()
        .expect("Live requires OAuth even when API Key credentials are available");
    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    assert_eq!(error.send_state(), UpstreamSendState::NotSent);
    for kind in [ImageRequestKind::Generation, ImageRequestKind::Edit] {
        let mut stream = provider
            .clone()
            .execute(
                planned_provider_endpoint_request(
                    "openai",
                    image(kind, json!({"model":"gpt-image-2"})),
                ),
                context("req_api_key_images", CancellationToken::new()),
            )
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    }
}

#[tokio::test]
async fn successful_images_and_live_rearm_oauth_recovery() {
    for request in plan_restricted_requests(json!({"model":"gpt-image-2","prompt":"test"})) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/codex/images/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":[]})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/codex/realtime/calls"))
            .respond_with(
                ResponseTemplate::new(201)
                    .insert_header("location", "/v1/live/call_recovery")
                    .insert_header("content-type", "application/sdp")
                    .set_body_string("v=0\r\n"),
            )
            .mount(&server)
            .await;
        let store = Arc::new(MemoryAccountStore::default());
        oauth_account(&store, PLUS, Some("plus")).await;
        let provider = provider_with_base_url(&store, server.uri());
        let before = super::upstream_adapter::selected_adapter_connection(
            provider.clone(),
            "req_before_refresh",
            Default::default(),
        )
        .await;
        before
            .record_failure(gateway_core::error::ProviderError::new(
                ProviderErrorKind::Unauthorized,
                UpstreamSendState::Sent,
            ))
            .await;
        store
            .repository()
            .rotate_refreshed_oauth_secret(
                &store.account(PLUS).unwrap(),
                secret("refreshed-endpoint"),
                Some(SystemTime::now() + Duration::from_secs(3600)),
                None,
            )
            .await
            .unwrap();
        let mut stream = provider
            .clone()
            .execute(
                request,
                context("req_endpoint_success", CancellationToken::new()),
            )
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        let renewed = super::upstream_adapter::selected_adapter_connection(
            provider,
            "req_after_success",
            Default::default(),
        )
        .await;
        renewed
            .record_failure(gateway_core::error::ProviderError::new(
                ProviderErrorKind::Unauthorized,
                UpstreamSendState::Sent,
            ))
            .await;
        let account = store.account(PLUS).unwrap();
        assert_eq!(account.credential_state(), CredentialState::Ready);
        assert!(account.access_token_expires_at().unwrap() <= SystemTime::now());
    }
}

#[tokio::test]
async fn discovery_prefers_paid_oauth_and_sound_is_denied_without_it() {
    use super::super::media::{call, handshake, request, send};
    let server = MockServer::start().await;
    handshake(&server).await;
    Mock::given(method("POST"))
        .and(path("/ps/mcp"))
        .and(wiremock::matchers::body_partial_json(
            json!({"method":"tools/list"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"jsonrpc":"2.0","id":1,"result":{"tools":[
                {"name":"video_understanding.get_metadata","inputSchema":{"type":"object"}},
                {"name":"sound.generate_audio","inputSchema":{"type":"object"}}
            ]}}),
        ))
        .expect(2)
        .mount(&server)
        .await;
    let store = Arc::new(MemoryAccountStore::default());
    for (id, plan) in FREE.into_iter().zip([Some("free"), None, Some("unknown")]) {
        oauth_account(&store, id, plan).await;
        store.set_scheduling(id, None, AccountWeight::new(100).unwrap());
    }
    let provider = provider_with_base_url(&store, server.uri());
    let list = || {
        request(
            "video-mcp",
            json!({"jsonrpc":"2.0","id":7,"method":"tools/list"}),
        )
    };
    let sound = || {
        call(
            "sound.generate_audio",
            json!({"seconds":1,"caption":{"description":"rain"}}),
        )
    };
    let key = "key_eligibility";
    let reply = send(&provider, list(), key).await.unwrap();
    assert_eq!(reply["result"]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(
        send(&provider, sound(), key).await.unwrap_err().kind(),
        ProviderErrorKind::NoEligibleAccount
    );
    oauth_account(&store, PLUS, Some("plus")).await;
    let reply = send(&provider, list(), key).await.unwrap();
    assert_eq!(reply["result"]["tools"].as_array().unwrap().len(), 2);
    Mock::given(method("POST"))
        .and(path("/ps/mcp"))
        .and(wiremock::matchers::body_partial_json(
            json!({"method":"tools/call"}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc":"2.0","id":7,"result":{"content":[]}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    send(&provider, sound(), key).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 9);
    for req in &requests[3..] {
        assert_eq!(req.headers["chatgpt-account-id"], format!("chatgpt-{PLUS}"));
    }
}
