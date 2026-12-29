//! OpenAI Skydive 通话信令、付费 OAuth 准入、活跃通话占用与冲突避让测试

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use chrono::Utc;
use futures::{StreamExt, future::BoxFuture};
use gateway_core::account::{
    AccountAffinity, AccountModelAccess, AccountModelAccessMode, GroupPermissions,
    ProviderAccountId, ProviderAccountStore as _, QuotaAccessChange, QuotaEvidence, QuotaState,
};
use gateway_core::engine::{
    AccountAttemptContext, AttemptContext, ModelRequestId, RequestAttemptContext,
    execution::ClientTransport,
    middleware::{
        FrozenMiddlewarePlan, MiddlewareContext, MiddlewareError, MiddlewareHeader,
        MiddlewareMount, MiddlewareNext, MiddlewarePlan, MiddlewareRequest, MiddlewareResponse,
        outbound,
    },
    provider::{Provider as _, ProviderRequest, ProviderStream},
};
use gateway_core::error::{GatewayError, ProviderError, ProviderErrorKind};
use gateway_core::event::ProviderResponseHeader;
use gateway_core::lifecycle::CancellationToken;
use gateway_core::operation::{
    Operation, ProviderHttpHeader, ProviderHttpMethod, ProviderHttpRequest, RawHttpPayload,
};
use gateway_core::policy::ClientApiKeyId;
use gateway_core::routing::{
    AccountGroupId, ClientRoutingScope, ConfigRevision, FrozenAccountScope, ProviderKind,
    RoutingContext, RoutingGroupSnapshot, RuntimeAccount, RuntimeAccountDirectory, RuntimeSnapshot,
    extensions::{ExtensionSetId, ExtensionSetLease, ExtensionSetReference},
};
use gateway_core::settings::SettingsValues;
use provider_openai::CodexProvider;
use provider_openai::credential::{ImportCodexOAuthCredential, ResponsesTransport};
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

use super::contract::{
    AccountObservations, outbound_context, provider_with_affinity_and_base_url_and_leases,
    provider_with_base_url,
};
use crate::support::{
    MemoryAccountStore, MemorySessionAffinity, TestLeaseCoordinator, account_policy, profile,
    secret,
};

const FIRST: &str = "acct_skydive_first";
const SECOND: &str = "acct_skydive_second";
const KEY_A: &str = "key_skydive_alpha";
const KEY_B: &str = "key_skydive_beta";
const KEY_C: &str = "key_skydive_gamma";
const SKYDIVE_UA: &str = "Skydive/26.1222_rc1.1002638 CFNetwork/3860.400.51 Darwin/25.3.0";

async fn seed_oauth_with_plan(store: &Arc<MemoryAccountStore>, id: &str, plan_type: Option<&str>) {
    let mut verified = profile(&format!("chatgpt-{id}"));
    verified.plan_type = plan_type.map(str::to_owned);
    store
        .seed_oauth_credential(ImportCodexOAuthCredential {
            account_id: id.to_owned(),
            name: id.to_owned(),
            secret: secret(&format!("at-{id}")),
            verified_account: verified,
            next_refresh_at: Some(Utc::now() + chrono::Duration::minutes(30)),
            enabled: true,
        })
        .await;
}

fn scope_for_accounts(
    accounts: &[&str],
    permissions: GroupPermissions,
    model_access: AccountModelAccess,
) -> Arc<FrozenAccountScope> {
    let group = AccountGroupId::new("grp_00000000000000000000000000000001").expect("group id");
    let provider = ProviderKind::new("openai").expect("provider kind");
    let entries = accounts
        .iter()
        .map(|id| {
            (
                ProviderAccountId::new(*id).expect("account id"),
                RuntimeAccount::new(provider.clone(), BTreeSet::from([group.clone()]))
                    .with_model_access(model_access.clone()),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let directory = RuntimeAccountDirectory::new(entries);
    let routing = ClientRoutingScope::restricted(
        vec![RoutingGroupSnapshot::new(
            group.clone(),
            "Skydive".to_owned(),
        )],
        BTreeSet::from([group]),
        BTreeSet::from([provider]),
    )
    .expect("restricted scope");
    Arc::new(FrozenAccountScope::new(Arc::new(directory), routing).with_permissions(permissions))
}

fn global_unrestricted_scope(accounts: &[&str]) -> Arc<FrozenAccountScope> {
    let provider = ProviderKind::new("openai").expect("provider kind");
    let entries = accounts
        .iter()
        .map(|id| {
            (
                ProviderAccountId::new(*id).expect("account id"),
                RuntimeAccount::new(provider.clone(), BTreeSet::new()),
            )
        })
        .collect::<BTreeMap<_, _>>();
    Arc::new(FrozenAccountScope::new(
        Arc::new(RuntimeAccountDirectory::new(entries)),
        ClientRoutingScope::all_accounts(),
    ))
}

fn attempt_for(
    key: &str,
    scope: Arc<FrozenAccountScope>,
    affinity: AccountAffinity,
) -> AttemptContext {
    let policy = account_policy()
        .with_account_affinity(affinity)
        .with_migrate_session_on_account_loss(false);
    AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new("req_skydive_provider").expect("request id"),
            ClientApiKeyId::new(key).expect("client key id"),
        ),
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(30),
        policy,
        AccountAttemptContext::new(BTreeSet::new(), None, None).with_account_scope(scope),
        None,
        CancellationToken::new(),
    )
}

fn skydive_request(
    endpoint: &str,
    query: Option<&str>,
    headers: &[(&str, &[u8])],
    body: Bytes,
) -> ProviderRequest {
    skydive_request_with_method(endpoint, ProviderHttpMethod::Post, query, headers, body)
}

fn skydive_get_request(
    endpoint: &str,
    query: Option<&str>,
    headers: &[(&str, &[u8])],
) -> ProviderRequest {
    skydive_request_with_method(
        endpoint,
        ProviderHttpMethod::Get,
        query,
        headers,
        Bytes::new(),
    )
}

fn skydive_request_with_method(
    endpoint: &str,
    method: ProviderHttpMethod,
    query: Option<&str>,
    headers: &[(&str, &[u8])],
    body: Bytes,
) -> ProviderRequest {
    let operation = Operation::ProviderHttp(
        ProviderHttpRequest::new(
            endpoint,
            method,
            query.map(str::to_owned),
            headers
                .iter()
                .map(|(name, value)| ProviderHttpHeader::new(*name, Bytes::copy_from_slice(value)))
                .collect(),
            RawHttpPayload::new("openai", body).expect("raw payload"),
        )
        .expect("provider http request"),
    );
    let plan = skydive_plan(&operation);
    ProviderRequest::new(operation, plan.candidates()[0].clone())
}

fn skydive_plan(operation: &Operation) -> gateway_core::routing::RoutingPlan {
    let provider = ProviderKind::new("openai").expect("provider kind");
    let snapshot = RuntimeSnapshot::new(
        ConfigRevision::new(1).expect("revision"),
        SettingsValues::new(2, "smart", BTreeMap::new(), None, None)
            .with_max_same_account_retries(1),
        vec![provider.clone()],
        Vec::new(),
        Vec::new(),
    )
    .expect("snapshot");
    let scope = scope_for_accounts(
        &[FIRST, SECOND],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    snapshot
        .plan_provider_endpoint(
            &provider,
            None,
            operation,
            scope,
            &RoutingContext::default(),
        )
        .expect("plan")
}

async fn execute_skydive(
    provider: &Arc<CodexProvider>,
    request: ProviderRequest,
    context: AttemptContext,
) -> Result<(String, Option<u16>, Vec<ProviderResponseHeader>, Bytes), ProviderError> {
    let mut stream = Arc::clone(provider).execute(request, context).await?;
    let account_id = stream.metadata().provider_account_id().as_str().to_owned();
    let mut status = None;
    let mut headers = Vec::new();
    let mut body = None;
    while let Some(event) = stream.next().await {
        let event = event?;
        if let Some(observation) = event.response_observation() {
            status = observation.status_code();
            headers = observation.client_headers().to_vec();
        }
        let (_, wire) = event.into_parts();
        if let Some(wire) = wire {
            body = wire.into_raw_http_body();
        }
    }
    Ok((account_id, status, headers, body.unwrap_or_default()))
}

#[tokio::test]
async fn skydive_preserves_client_ua_strips_codex_model_headers_and_respects_custom_base_prefix() {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("pro")).await;
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/openai/realtime/sd"))
        .respond_with(
            ResponseTemplate::new(201)
                .insert_header("content-type", "application/sdp")
                .insert_header("openai-cache-expires-at", "1798761600")
                .insert_header("set-cookie", "__cf_bm=updated")
                .set_body_raw("v=0\r\na=answer\r\n", "application/sdp"),
        )
        .expect(2)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/openai/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&upstream)
        .await;

    // 自定义反代前置子路径 /openai/backend-api 下，realtime/sd 仅剥离尾部 /backend-api 并保留 /openai
    let provider = provider_with_base_url(&store, format!("{}/openai/backend-api", upstream.uri()));
    let scope = scope_for_accounts(
        &[FIRST],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );

    let (account, status, headers, body) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            Some("voice=marin&future_flag=1"),
            &[
                ("content-type", b"application/sdp"),
                ("user-agent", SKYDIVE_UA.as_bytes()),
                ("originator", b"spoofed-originator"),
                ("version", b"9.9.9"),
                ("x-openai-authorization", b"Bearer leaked-client-key"),
                ("openai-organization", b"foreign-org"),
                ("x-skydive-client", b"ios-test"),
            ],
            Bytes::from_static(b"v=0\r\na=offer\r\n"),
        ),
        attempt_for(KEY_A, scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("realtime/sd should succeed");
    assert_eq!(account, FIRST);
    assert_eq!(status, Some(201));
    assert_eq!(body.as_ref(), b"v=0\r\na=answer\r\n");
    assert!(
        headers
            .iter()
            .any(|h| h.name() == "openai-cache-expires-at" && h.value().as_ref() == b"1798761600")
    );
    assert!(headers.iter().all(|h| h.name() != "set-cookie"));

    let feedback_payload = Bytes::from(
        json!({
            "conversation_id": "conv_skydive_1",
            "rating": "thumbs_up",
            "unknown_nested": {"keep": [1, 2, 3]}
        })
        .to_string(),
    );
    let (_, fb_status, _, fb_body) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("content-type", b"application/json"),
                ("user-agent", SKYDIVE_UA.as_bytes()),
                ("originator", b"spoofed-originator"),
                ("version", b"9.9.9"),
            ],
            feedback_payload.clone(),
        ),
        attempt_for(KEY_A, scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("feedback/complete should succeed");
    assert_eq!(fb_status, Some(204));
    assert!(fb_body.is_empty());

    // 入站缺失 User-Agent 时回退画像 User-Agent，同时仍不注入 originator 与 version；/v1 后缀同样正确剥离
    let v1_provider = provider_with_base_url(&store, format!("{}/openai/v1", upstream.uri()));
    let (_, v1_status, _, _) = execute_skydive(
        &v1_provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("content-type", b"application/sdp")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, scope, AccountAffinity::Preferred),
    )
    .await
    .expect("/v1 base_url realtime/sd should succeed");
    assert_eq!(v1_status, Some(201));

    let received = upstream.received_requests().await.expect("received");
    assert_eq!(received.len(), 3);
    assert_eq!(received[0].url.path(), "/openai/realtime/sd");
    assert_eq!(received[0].url.query(), Some("voice=marin&future_flag=1"));
    assert_eq!(received[0].body, b"v=0\r\na=offer\r\n");
    assert_eq!(
        received[0].headers["authorization"],
        format!("Bearer at-{FIRST}")
    );
    assert_eq!(
        received[0].headers["chatgpt-account-id"],
        format!("chatgpt-{FIRST}")
    );
    assert_eq!(received[0].headers["user-agent"], SKYDIVE_UA);
    assert_eq!(received[0].headers["x-skydive-client"], "ios-test");
    for forbidden in [
        "originator",
        "version",
        "x-openai-authorization",
        "openai-organization",
    ] {
        assert!(
            !received[0].headers.contains_key(forbidden),
            "leaked {forbidden}"
        );
    }

    assert_eq!(
        received[1].url.path(),
        "/openai/backend-api/conversation/voice/skydive/feedback/complete"
    );
    assert_eq!(received[1].headers["user-agent"], SKYDIVE_UA);
    assert!(!received[1].headers.contains_key("originator"));
    assert!(!received[1].headers.contains_key("version"));
    assert_eq!(received[1].body, feedback_payload.as_ref());

    assert_eq!(received[2].url.path(), "/openai/realtime/sd");
    assert!(received[2].headers.contains_key("user-agent"));
    assert_ne!(received[2].headers["user-agent"], SKYDIVE_UA);
    assert!(!received[2].headers.contains_key("originator"));
    assert!(!received[2].headers.contains_key("version"));
}

fn privacy_attempt(
    endpoint: &str,
    middleware: Option<Arc<dyn MiddlewarePlan>>,
    edit: gateway_core::settings::privacy::PrivacyRule,
) -> AttemptContext {
    use crate::transport::privacy::{policy, rule};
    use gateway_core::settings::privacy::{PrivacyAction, PrivacyScope};

    let mut steps = rule(
        PrivacyScope::RequestHeader,
        "x-skydive-client",
        PrivacyAction::RegexReplace,
    );
    steps.steps[0].pattern = Some("ios".to_owned());
    steps.steps[0].replacement = "ios-once".to_owned();
    steps.steps.extend(edit.steps);
    let compiled =
        provider_openai::transport::privacy::compile(&policy(vec![steps])).expect("privacy");
    AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new("req_skydive_privacy").expect("request id"),
            ClientApiKeyId::new(KEY_A).expect("client key id"),
        )
        .with_privacy(Some(compiled))
        .with_middleware(
            middleware.map(freeze_skydive_attempt),
            Arc::from([]),
            endpoint.to_owned(),
            ClientTransport::HttpJson,
        ),
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(30),
        account_policy(),
        AccountAttemptContext::new(BTreeSet::new(), None, None)
            .with_account_scope(global_unrestricted_scope(&[FIRST])),
        None,
        CancellationToken::new(),
    )
}

#[tokio::test]
async fn skydive_applies_json_privacy_to_feedback_once_and_keeps_sdp_opaque() {
    use crate::transport::privacy::rule;
    use gateway_core::settings::privacy::{PrivacyAction, PrivacyScope};

    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("pro")).await;
    let server = MockServer::start().await;
    Mock::given(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .mount(&server)
        .await;
    Mock::given(path(
        "/backend-api/conversation/voice/skydive/feedback/complete",
    ))
    .respond_with(ResponseTemplate::new(204))
    .mount(&server)
    .await;
    let provider = provider_with_base_url(&store, format!("{}/backend-api", server.uri()));
    let headers = [("x-skydive-client", b"ios" as &[u8])];
    let remove = || {
        rule(
            PrivacyScope::RequestBody,
            "$.deviceName",
            PrivacyAction::RemoveField,
        )
    };
    let feedback = |body| skydive_request("skydive-feedback-complete", None, &headers, body);
    let endpoint = "/v1/openai/backend-api/conversation/voice/skydive/feedback/complete";
    let sdp = Bytes::from_static(b"v=0\r\na=offer\r\n");
    execute_skydive(
        &provider,
        skydive_request("skydive-realtime-sd", None, &headers, sdp.clone()),
        privacy_attempt("/v1/openai/realtime/sd", None, remove()),
    )
    .await
    .expect("opaque SDP");
    let body = Bytes::from_static(br#"{"deviceName":"phone","rating":5}"#);
    let mut invalid = rule(
        PrivacyScope::RequestBody,
        "$.deviceName",
        PrivacyAction::SetValue,
    );
    invalid.steps[0].value = json!(42);
    let rejected = execute_skydive(
        &provider,
        feedback(body.clone()),
        privacy_attempt(endpoint, None, invalid),
    )
    .await
    .expect_err("privacy rejection");
    assert_eq!(
        rejected.send_state(),
        gateway_core::upstream::UpstreamSendState::NotSent
    );
    assert!(rejected.retry_is_prohibited());
    execute_skydive(
        &provider,
        feedback(body),
        privacy_attempt(endpoint, None, remove()),
    )
    .await
    .expect("sanitize feedback");
    let raw = Bytes::from_static(br#"{ "rating":4, "rating":5 }"#);
    execute_skydive(
        &provider,
        feedback(raw.clone()),
        privacy_attempt(endpoint, None, remove()),
    )
    .await
    .expect("unmatched feedback");
    let received = server.received_requests().await.expect("requests");
    assert_eq!(received.len(), 3);
    assert_eq!(received[0].body, sdp.as_ref());
    assert_eq!(
        serde_json::from_slice::<Value>(&received[1].body).expect("feedback"),
        json!({"rating":5})
    );
    assert_eq!(received[2].body, raw.as_ref());
    for request in &received {
        assert_eq!(request.headers["x-skydive-client"], "ios-once");
    }
}

#[tokio::test]
async fn skydive_enforces_live_group_feature_and_paid_oauth_account_eligibility() {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, "acct_free", Some("free")).await;
    seed_oauth_with_plan(&store, "acct_unknown", None).await;
    seed_oauth_with_plan(&store, "acct_plus", Some("plus")).await;
    let upstream = MockServer::start().await;
    store
        .seed_api_key("acct_apikey", upstream.uri(), ResponsesTransport::Http)
        .await;
    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .expect(1)
        .mount(&upstream)
        .await;

    let provider = provider_with_base_url(&store, format!("{}/backend-api", upstream.uri()));
    let all_ids = ["acct_free", "acct_unknown", "acct_apikey", "acct_plus"];

    // 关闭 allowLive 时必须在选号前返回 403 live_disabled
    let denied_scope = scope_for_accounts(
        &all_ids,
        GroupPermissions {
            live: false,
            ..Default::default()
        },
        AccountModelAccess::all(),
    );
    let denied = execute_skydive(
        &provider,
        skydive_request("skydive-realtime-sd", None, &[], Bytes::from_static(b"v=0")),
        attempt_for(KEY_A, denied_scope, AccountAffinity::Preferred),
    )
    .await
    .expect_err("live disabled must reject");
    assert_eq!(
        GatewayError::from_provider(&denied).client_error_code(),
        Some("live_disabled")
    );

    // 即使账号设置了仅文本模型白名单，付费 OAuth 账号仍可服务无模型目录绑定的 Skydive
    let restricted_models_scope = scope_for_accounts(
        &all_ids,
        GroupPermissions::default(),
        AccountModelAccess::new(AccountModelAccessMode::Allowlist, vec!["gpt-5.4".into()])
            .expect("allowlist"),
    );
    let (selected, _, _, _) = execute_skydive(
        &provider,
        skydive_request("skydive-realtime-sd", None, &[], Bytes::from_static(b"v=0")),
        attempt_for(
            KEY_A,
            restricted_models_scope.clone(),
            AccountAffinity::Preferred,
        ),
    )
    .await
    .expect("paid account should succeed");
    assert_eq!(selected, "acct_plus");

    // 停用唯一付费 OAuth 账号后，Free / 未知套餐 / API Key 账号均不可顶替
    store
        .set_enabled(&ProviderAccountId::new("acct_plus").expect("id"), false)
        .await
        .expect("disable");
    let ineligible = execute_skydive(
        &provider,
        skydive_request("skydive-realtime-sd", None, &[], Bytes::from_static(b"v=0")),
        attempt_for(KEY_B, restricted_models_scope, AccountAffinity::Preferred),
    )
    .await
    .expect_err("no eligible paid account");
    assert_eq!(ineligible.kind(), ProviderErrorKind::NoEligibleAccount);
}

#[tokio::test]
async fn skydive_occupancy_avoids_busy_accounts_for_global_keys_and_blocks_foreign_feedback() {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("pro")).await;
    seed_oauth_with_plan(&store, SECOND, Some("plus")).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let leases = Arc::new(TestLeaseCoordinator::default());
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .mount(&upstream)
        .await;

    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("{}/backend-api", upstream.uri()),
        leases,
    );
    // 使用未绑定分组的全局 AllAccounts Client Key 验证惰性 O(1) 占用避让与并发扇出
    let global_scope = global_unrestricted_scope(&[FIRST, SECOND]);

    let (res_one, res_two) = tokio::join!(
        execute_skydive(
            &provider,
            skydive_request(
                "skydive-realtime-sd",
                None,
                &[("session-id", b"0195f3c0-0000-7000-8000-000000000001")],
                Bytes::from_static(b"v=0\r\n"),
            ),
            attempt_for(KEY_A, global_scope.clone(), AccountAffinity::Strict),
        ),
        execute_skydive(
            &provider,
            skydive_request(
                "skydive-realtime-sd",
                None,
                &[("session-id", b"0195f3c0-0000-7000-8000-000000000002")],
                Bytes::from_static(b"v=0\r\n"),
            ),
            attempt_for(KEY_A, global_scope.clone(), AccountAffinity::Strict),
        ),
    );
    let (acct_one, _, _, _) = res_one.expect("first concurrent call");
    let (acct_two, _, _, _) = res_two.expect("second concurrent call");
    assert_ne!(acct_one, acct_two);

    // 同一会话的 ICE 重协商允许继续复用自身占用的账号
    let (renegotiated, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-000000000001")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, global_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("renegotiation");
    assert_eq!(renegotiated, acct_one);

    // 全池账号均被其他会话活跃通话占用时，realtime/sd 与 feedback/complete 均拒绝借用并返回 Retry-After
    let requests_before_busy = upstream.received_requests().await.expect("received").len();
    for blocked_endpoint in ["skydive-realtime-sd", "skydive-feedback-complete"] {
        let busy = execute_skydive(
            &provider,
            skydive_request(
                blocked_endpoint,
                None,
                &[("content-type", b"application/json")],
                Bytes::from_static(b"{}"),
            ),
            attempt_for(KEY_C, global_scope.clone(), AccountAffinity::Strict),
        )
        .await
        .expect_err("must not borrow an account in an active foreign call");
        assert_eq!(busy.kind(), ProviderErrorKind::AccountCapacityUnavailable);
        assert_eq!(busy.retry_after(), Some(Duration::from_secs(15)));
    }
    assert_eq!(
        upstream.received_requests().await.expect("received").len(),
        requests_before_busy
    );

    // 会话 2 提交 feedback/complete 命中原账号并立即释放占用，随后第三个会话即可成功复用该账号
    let (feedback_acct, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-000000000002"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, global_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("owner feedback/complete");
    assert_eq!(feedback_acct, acct_two);

    let (recovered_acct, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_C, global_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("call after release");
    assert_eq!(recovered_acct, acct_two);

    // 混合池场景：仅剩的空闲账号 acct_one 已被会话 1 占用，另一账号 acct_two 若处于额度耗尽状态，
    // 先由 KEY_C 释放 acct_two 再将其标记为 QuotaExhausted，其他会话请求必须返回 503 容量繁忙而非误报全池额度耗尽
    let (_, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[("content-type", b"application/json")],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_C, global_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("release acct_two before quota exhaustion");
    let exhausted = store.account(&acct_two).expect("acct_two record");
    store
        .apply_quota_access(QuotaAccessChange {
            account_id: exhausted.id().clone(),
            expected_revision: exhausted.revision(),
            state: QuotaState::exhausted(QuotaEvidence::UsageLimitReached, SystemTime::now(), None),
        })
        .await
        .expect("mark acct_two quota exhausted");

    for blocked_endpoint in ["skydive-realtime-sd", "skydive-feedback-complete"] {
        let mixed_busy = execute_skydive(
            &provider,
            skydive_request(
                blocked_endpoint,
                None,
                &[("content-type", b"application/json")],
                Bytes::from_static(b"{}"),
            ),
            attempt_for(KEY_B, global_scope.clone(), AccountAffinity::Strict),
        )
        .await
        .expect_err("mixed pool with occupied healthy + quota exhausted must report busy");
        assert_eq!(
            mixed_busy.kind(),
            ProviderErrorKind::AccountCapacityUnavailable
        );
        assert_eq!(mixed_busy.retry_after(), Some(Duration::from_secs(15)));
    }
}

#[tokio::test]
async fn skydive_core_retry_keeps_the_original_dial_order_across_feedback() {
    use super::contract::{TestExecutionStore, execution_request};
    use gateway_core::engine::{
        AttemptCoordinator, EngineError, GatewayEngine,
        provider::{Provider, ProviderRegistry},
    };
    for (hangup, redial) in [(false, false), (true, false), (true, true)] {
        let store = Arc::new(MemoryAccountStore::default());
        seed_oauth_with_plan(&store, FIRST, Some("pro")).await;
        let affinity = Arc::new(MemorySessionAffinity::default());
        let upstream = MockServer::start().await;
        Mock::given(path("/realtime/sd"))
            .respond_with(
                ResponseTemplate::new(503)
                    .insert_header("retry-after", "0")
                    .set_body_json(json!({
                        "error":{"code":"server_error","message":"temporarily unavailable"}
                    })),
            )
            .up_to_n_times(1)
            .mount(&upstream)
            .await;
        Mock::given(path("/realtime/sd"))
            .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
            .mount(&upstream)
            .await;
        Mock::given(path(
            "/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(ResponseTemplate::new(204))
        .mount(&upstream)
        .await;
        let provider = provider_with_affinity_and_base_url_and_leases(
            &store,
            Arc::clone(&affinity),
            format!("{}/backend-api", upstream.uri()),
            Arc::new(TestLeaseCoordinator::default()),
        );
        let providers =
            ProviderRegistry::new([Arc::clone(&provider) as Arc<dyn Provider>]).expect("registry");
        let records = Arc::<TestExecutionStore>::default();
        let (retry, resume) = records.before_retry.arm();
        let coordinator = AttemptCoordinator::new(GatewayEngine::new(records, providers));
        let headers = [(
            "session-id",
            b"0195f3c0-0000-7000-8000-000000000040" as &[u8],
        )];
        let dial = || {
            skydive_request(
                "skydive-realtime-sd",
                None,
                &headers,
                Bytes::from_static(b"v=0\r\n"),
            )
        };
        let operation = dial().operation().clone();
        let plan = skydive_plan(&operation);
        let mut request =
            execution_request("req_skydive_retry", &operation, Duration::from_secs(15));
        request.client_api_key_ref = ClientApiKeyId::new(KEY_A).expect("key");
        request.requested_model = None;
        request.endpoint = "skydive-realtime-sd".to_owned();
        let mut session = coordinator
            .start(
                request,
                operation,
                plan,
                None,
                None,
                CancellationToken::new(),
            )
            .await
            .expect("session");
        let result = session.collect_uncommitted();
        tokio::pin!(result);
        // Core 已决定重试 503，下一次调用 Provider 前先完成挂断或重新拨号
        tokio::select! {
            ()=retry.notified()=>{},
            early=&mut result=>panic!("retry not reached: {early:?}"),
        }
        let attempt = || {
            attempt_for(
                KEY_A,
                global_unrestricted_scope(&[FIRST]),
                AccountAffinity::Preferred,
            )
        };
        let feedback = || {
            skydive_request(
                "skydive-feedback-complete",
                None,
                &headers,
                Bytes::from_static(b"{}"),
            )
        };
        if hangup {
            let (_, status, _, _) = execute_skydive(&provider, feedback(), attempt())
                .await
                .expect("feedback");
            assert_eq!(status, Some(204));
        }
        if redial {
            execute_skydive(&provider, dial(), attempt())
                .await
                .expect("new dial");
        }
        resume.notify_one();
        let outcome = result.await;
        if hangup {
            let Err(EngineError::Provider(error)) = outcome else {
                panic!("ended call retried: {outcome:?}")
            };
            // 重试在准备阶段被拒绝，Core 仍对外保留上游原始错误
            assert_eq!(error.upstream_status(), Some(503), "{error:?}");
        } else {
            outcome.expect("ordinary retry succeeds");
        }
        let posts = upstream
            .received_requests()
            .await
            .expect("requests")
            .into_iter()
            .filter(|r| r.url.path() == "/realtime/sd")
            .count();
        assert_eq!(posts, if hangup && !redial { 1 } else { 2 });
        if !hangup || redial {
            assert_eq!(affinity.skydive_active_resource_count(), 2);
            execute_skydive(&provider, feedback(), attempt())
                .await
                .expect("release current call");
        }
        assert_eq!(affinity.skydive_active_resource_count(), 0);
    }
}

#[tokio::test]
async fn skydive_409_conflict_cools_down_account_and_migrates_next_call_under_strict_affinity() {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("pro")).await;
    seed_oauth_with_plan(&store, SECOND, Some("pro")).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let leases = Arc::new(TestLeaseCoordinator::default());
    let upstream = MockServer::start().await;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(move |_: &wiremock::Request| {
            if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                ResponseTemplate::new(409)
                    .set_body_json(json!({"detail": "active voice call already exists"}))
            } else {
                ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp")
            }
        })
        .expect(2)
        .mount(&upstream)
        .await;

    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        affinity,
        format!("{}/backend-api", upstream.uri()),
        leases,
    );
    let scope = scope_for_accounts(
        &[FIRST, SECOND],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );

    let conflict = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect_err("first call returns 409");
    assert_eq!(conflict.upstream_status(), Some(409));
    assert!(conflict.retry_is_prohibited());

    // 冷却账号不接收其他会话的挂断反馈
    let first = &upstream.received_requests().await.expect("first offer")[0];
    let auth = first.headers["authorization"]
        .to_str()
        .expect("authorization");
    let cooled = auth.strip_prefix("Bearer at-").expect("account");
    let only_cooled = scope_for_accounts(
        &[cooled],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let blocked = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_B, only_cooled, AccountAffinity::Preferred),
    )
    .await
    .expect_err("unowned feedback cannot use a cooling account");
    assert_eq!(
        blocked.kind(),
        ProviderErrorKind::AccountCapacityUnavailable
    );
    assert!(blocked.retry_after().is_some());
    assert_eq!(
        upstream
            .received_requests()
            .await
            .expect("no feedback")
            .len(),
        1
    );

    // 同一 Key 再次建连时，必须逃逸刚发生 409 冲突的账号并切到另一空闲账号
    let (second_account, status, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, scope, AccountAffinity::Strict),
    )
    .await
    .expect("retry migrates to idle account");
    assert_eq!(status, Some(201));

    let received = upstream.received_requests().await.expect("received");
    assert_eq!(received.len(), 2);
    assert_ne!(
        received[0].headers["authorization"],
        received[1].headers["authorization"]
    );
    assert_eq!(
        received[1].headers["authorization"],
        format!("Bearer at-{second_account}")
    );
}

#[tokio::test]
async fn skydive_renegotiation_conflict_recovers_local_cooldown_without_replay() {
    use std::sync::atomic::Ordering;
    let store = Arc::new(MemoryAccountStore::default());
    for account in [FIRST, SECOND] {
        seed_oauth_with_plan(&store, account, Some("pro")).await;
    }
    let scope = scope_for_accounts(
        &[FIRST, SECOND],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    for (reads, writes, redial_status) in [
        (0, 0, Some(201)),
        (0, 0, Some(500)),
        (0, 0, None),
        (1, 0, None),
        (0, 1, None),
        (0, 6, None),
    ] {
        let affinity = Arc::new(MemorySessionAffinity::default());
        let faults = Arc::clone(&affinity);
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/realtime/sd"))
            .respond_with(move |request: &wiremock::Request| {
                if request.body.ends_with(b"a=conflict\r\n") {
                    faults.fail_resource_read_at.store(reads, Ordering::Relaxed);
                    faults
                        .fail_resource_replaces
                        .store(writes, Ordering::Relaxed);
                    ResponseTemplate::new(409).set_body_json(json!({"detail": "conflict"}))
                } else if request.body.ends_with(b"a=redial\r\n") && redial_status == Some(500) {
                    ResponseTemplate::new(500)
                } else {
                    ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp")
                }
            })
            .expect(if redial_status.is_some() { 4 } else { 3 })
            .mount(&upstream)
            .await;
        let closing = reads == 0 && writes == 0;
        if closing {
            Mock::given(method("POST"))
                .and(path(
                    "/backend-api/conversation/voice/skydive/feedback/complete",
                ))
                .respond_with(ResponseTemplate::new(503))
                .expect(1)
                .mount(&upstream)
                .await;
        }
        let provider = provider_with_affinity_and_base_url_and_leases(
            &store,
            Arc::clone(&affinity),
            format!("{}/backend-api", upstream.uri()),
            Arc::new(TestLeaseCoordinator::default()),
        );
        let offer = async |body: &'static [u8]| {
            execute_skydive(
                &provider,
                skydive_request("skydive-realtime-sd", None, &[], Bytes::from_static(body)),
                attempt_for(KEY_A, scope.clone(), AccountAffinity::Strict),
            )
            .await
        };
        let (owner, _, _, _) = offer(b"v=0\r\n").await.expect("open");
        let prepare = async |endpoint: &'static str, body: &'static [u8]| {
            let stream = Arc::clone(&provider)
                .execute(
                    skydive_request(endpoint, None, &[], Bytes::from_static(body)),
                    attempt_for(KEY_A, scope.clone(), AccountAffinity::Strict),
                )
                .await
                .expect("prepare original account");
            assert_eq!(stream.metadata().provider_account_id().as_str(), owner);
            stream
        };
        let mut renewal = prepare("skydive-realtime-sd", b"v=0\r\na=conflict\r\n").await;
        // 重协商先取得租约，挂断登记后才收到冲突。重拨在此期间可能已预占同一账号
        let feedback = if closing {
            Some(prepare("skydive-feedback-complete", b"{}").await)
        } else {
            None
        };
        let redial = if redial_status.is_some() {
            Some(prepare("skydive-realtime-sd", b"v=0\r\na=redial\r\n").await)
        } else {
            None
        };
        let background = (writes == 6).then(|| affinity.after_resource_replace.arm());
        let mut status = None;
        while let Some(event) = renewal.next().await {
            if let Err(error) = event {
                assert!(error.retry_is_prohibited());
                status = error.upstream_status();
            }
        }
        assert_eq!(status, Some(409), "reads={reads}, writes={writes}");
        if let Some((written, finish)) = background {
            tokio::time::timeout(Duration::from_secs(3), written.notified())
                .await
                .expect("finish local cooldown");
            finish.notify_one();
        }
        if let Some(mut feedback) = feedback {
            let mut status = None;
            while let Some(event) = feedback.next().await {
                if let Err(error) = event {
                    status = error.upstream_status();
                }
            }
            assert_eq!(status, Some(503));
        }
        if let Some(mut redial) = redial {
            let mut status = None;
            while let Some(event) = redial.next().await {
                if let Err(error) = event {
                    status = error.upstream_status();
                }
            }
            assert_eq!(status, redial_status.filter(|code| *code != 201));
        }
        let (next, _, _, _) = offer(b"v=0\r\n").await.expect("next offer");
        assert_eq!(
            owner == next,
            redial_status == Some(201),
            "reads={reads}, writes={writes}, redial={redial_status:?}"
        );
    }
}

#[tokio::test]
async fn skydive_prohibits_feedback_replay_on_upstream_error_and_supports_outbound_middleware() {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, "acct_provider_contract", Some("pro")).await;
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(
            "/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({"detail":"overloaded"})))
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .expect(1)
        .mount(&upstream)
        .await;

    let provider = provider_with_base_url(&store, format!("{}/backend-api", upstream.uri()));
    let scope = scope_for_accounts(
        &["acct_provider_contract"],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );

    let feedback_err = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[("content-type", b"application/json")],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, scope, AccountAffinity::Preferred),
    )
    .await
    .expect_err("feedback 503");
    assert!(feedback_err.retry_is_prohibited());

    // Stage::Outbound 插件可以观察并附加出站头到 /realtime/sd
    let (_, status, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("content-type", b"application/sdp")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        outbound_context("req_skydive_outbound", |outbound| {
            let gateway_core::engine::middleware::outbound::Target::Http { method, uri } =
                &outbound.target
            else {
                panic!("expected HTTP outbound target");
            };
            assert_eq!(method, reqwest::Method::POST);
            assert_eq!(uri.path(), "/realtime/sd");
            outbound
                .headers
                .push(gateway_core::engine::middleware::MiddlewareHeader::new(
                    "x-outbound-plugin",
                    Bytes::from_static(b"applied"),
                ));
            Ok(())
        }),
    )
    .await
    .expect("outbound plugin realtime/sd");
    assert_eq!(status, Some(201));
    let requests = upstream.received_requests().await.expect("received");
    let sd_req = requests
        .iter()
        .find(|req| req.url.path() == "/realtime/sd")
        .expect("realtime/sd request");
    assert_eq!(sd_req.headers["x-outbound-plugin"], "applied");
    let _: Value = serde_json::from_slice(&requests[0].body).expect("feedback error JSON");
}

#[derive(Debug)]
struct SkydiveTestExtensionLease;

impl ExtensionSetLease for SkydiveTestExtensionLease {
    fn is_ready(&self) -> bool {
        true
    }
}

#[derive(Debug)]
struct AttemptSessionRewriter {
    session_id: &'static [u8],
}

impl MiddlewarePlan for AttemptSessionRewriter {
    fn handle(
        &self,
        context: MiddlewareContext,
        request: MiddlewareRequest,
        next: MiddlewareNext,
    ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
        assert_eq!(context.mount(), MiddlewareMount::Attempt);
        let (protocol, mut headers, bytes) = request.clone().into_parts();
        headers.retain(|header| !header.name().eq_ignore_ascii_case("session-id"));
        headers.push(MiddlewareHeader::new(
            "session-id",
            Bytes::from_static(self.session_id),
        ));
        let account = context.account_id().expect("selected account").as_str();
        headers.push(MiddlewareHeader::new(
            "x-attempt-account",
            Bytes::copy_from_slice(account.as_bytes()),
        ));
        let bytes = if bytes.as_ref() == b"v=0\r\na=account\r\n" {
            Bytes::from(format!("v=0\r\na={account}\r\n"))
        } else {
            bytes
        };
        let rewritten = request
            .replace_parts(protocol, headers, bytes, None)
            .expect("replace attempt headers");
        next.run(rewritten)
    }
}

#[derive(Debug)]
struct AttemptShortCircuitRejecter;

impl MiddlewarePlan for AttemptShortCircuitRejecter {
    fn handle(
        &self,
        context: MiddlewareContext,
        _request: MiddlewareRequest,
        _next: MiddlewareNext,
    ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
        assert_eq!(context.mount(), MiddlewareMount::Attempt);
        Box::pin(async { Err(MiddlewareError::Rejected) })
    }
}

#[derive(Debug)]
struct AttemptBarrierPassthrough {
    rewrite: Option<&'static [u8]>,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl MiddlewarePlan for AttemptBarrierPassthrough {
    fn handle(
        &self,
        context: MiddlewareContext,
        request: MiddlewareRequest,
        next: MiddlewareNext,
    ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
        assert_eq!(context.mount(), MiddlewareMount::Attempt);
        let rewrite = self.rewrite;
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
            if let Some(session_id) = rewrite {
                return AttemptSessionRewriter { session_id }
                    .handle(context, request, next)
                    .await;
            }
            next.run(request).await
        })
    }
}

fn freeze_skydive_attempt(plan: Arc<dyn MiddlewarePlan>) -> FrozenMiddlewarePlan {
    let lease = ExtensionSetReference::new(
        ExtensionSetId::new("skydive-attempt-test".to_owned()).expect("extension set id"),
        Arc::new(SkydiveTestExtensionLease),
    );
    FrozenMiddlewarePlan::new(plan, lease)
}

fn attempt_with_middleware_and_rpm(
    key: &str,
    scope: Arc<FrozenAccountScope>,
    affinity: AccountAffinity,
    max_rpm_per_account: u32,
    middleware: Option<Arc<dyn MiddlewarePlan>>,
) -> AttemptContext {
    let policy = account_policy()
        .with_account_affinity(affinity)
        .with_migrate_session_on_account_loss(false)
        .with_max_rpm_per_account(max_rpm_per_account);
    AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new("req_skydive_provider").expect("request id"),
            ClientApiKeyId::new(key).expect("client key id"),
        )
        .with_middleware(
            middleware.map(freeze_skydive_attempt),
            Arc::from([]),
            "/v1/openai/realtime/sd".to_owned(),
            ClientTransport::HttpJson,
        ),
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(30),
        policy,
        AccountAttemptContext::new(BTreeSet::new(), None, None).with_account_scope(scope),
        None,
        CancellationToken::new(),
    )
}

#[tokio::test]
async fn skydive_successful_feedback_retries_local_release_without_replaying_upstream() {
    use std::sync::atomic::Ordering;

    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("pro")).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let upstream = MockServer::start().await;
    // 依次读取关闭记录、账号占用、正式归属、别名、两条临时索引，再复查在途首拨、主归属并续期计数
    let faults = [
        ("create", 0),
        ("read", 1),
        ("replace", 0),
        ("owner", 3),
        ("alias", 4),
        ("pending", 5),
        ("scan", 7),
        ("renew", 9),
        ("twice", 1),
    ];
    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .expect(faults.len() as u64)
        .mount(&upstream)
        .await;
    let on_feedback = Arc::clone(&affinity);
    let responses = std::sync::Mutex::new(faults.into_iter());
    Mock::given(method("POST"))
        .and(path(
            "/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(move |_: &wiremock::Request| {
            // 只给已到达上游的反馈注入清理故障，与发包前的归属读取次数无关
            let (fault, read) = responses
                .lock()
                .expect("faults")
                .next()
                .expect("one feedback per case");
            on_feedback
                .fail_resource_read_at
                .store(read, Ordering::Relaxed);
            on_feedback
                .fail_resource_creates
                .store(usize::from(fault == "create"), Ordering::Relaxed);
            on_feedback.fail_resource_replaces.store(
                usize::from(matches!(fault, "replace" | "twice")),
                Ordering::Relaxed,
            );
            ResponseTemplate::new(204)
        })
        .expect(faults.len() as u64)
        .mount(&upstream)
        .await;
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("{}/backend-api", upstream.uri()),
        Arc::new(TestLeaseCoordinator::default()),
    );
    let scope = scope_for_accounts(
        &[FIRST],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let attempt = || {
        attempt_with_middleware_and_rpm(
            KEY_A,
            scope.clone(),
            AccountAffinity::Strict,
            0,
            Some(Arc::new(AttemptSessionRewriter {
                session_id: b"0195f3c0-0000-7000-8000-0000000001f0",
            })),
        )
    };
    for (fault, _) in faults {
        execute_skydive(
            &provider,
            skydive_request(
                "skydive-realtime-sd",
                None,
                &[],
                Bytes::from_static(b"v=0\r\n"),
            ),
            attempt(),
        )
        .await
        .expect("open call");
        let mut stream = Arc::clone(&provider)
            .execute(
                skydive_request(
                    "skydive-feedback-complete",
                    None,
                    &[],
                    Bytes::from_static(b"{}"),
                ),
                attempt(),
            )
            .await
            .expect("register feedback");
        let retry = (fault == "twice").then(|| affinity.after_resource_remove.arm());
        let mut status = None;
        let mut failure = None;
        while let Some(event) = stream.next().await {
            match event {
                Ok(event) => {
                    if let Some(response) = event.response_observation() {
                        status = response.status_code();
                    }
                }
                Err(error) => failure = Some(error),
            }
        }
        if let Some((removed, resume)) = retry {
            let error = failure.expect("local cleanup interrupted twice");
            assert_eq!(
                error.send_state(),
                gateway_core::upstream::UpstreamSendState::Sent
            );
            assert!(error.retry_is_prohibited());
            // 后台释放按原身份移除占用和正式归属，不再向上游提交反馈
            removed.notified().await;
            let (finished, done) = affinity.after_resource_replace.arm();
            resume.notify_one();
            finished.notified().await;
            done.notify_one();
        } else {
            assert!(failure.is_none(), "{fault}: {failure:?}");
            assert_eq!(status, Some(204));
        }
        assert_eq!(affinity.skydive_active_resource_count(), 0, "{fault}");
        assert_eq!(
            affinity.fail_resource_read_at.load(Ordering::Relaxed),
            0,
            "{fault}"
        );
        assert_eq!(affinity.fail_resource_creates.load(Ordering::Relaxed), 0);
        assert_eq!(affinity.fail_resource_replaces.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn skydive_feedback_pins_call_owner_and_only_releases_captured_call_revision() {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("pro")).await;
    seed_oauth_with_plan(&store, SECOND, Some("plus")).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let leases = Arc::new(TestLeaseCoordinator::default());
    let upstream = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .mount(&upstream)
        .await;

    let feedback_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let feedback_counter = Arc::clone(&feedback_calls);
    let first_feedback_entered = Arc::new(tokio::sync::Notify::new());
    let first_feedback_entered_hook = Arc::clone(&first_feedback_entered);
    let release_first_feedback = Arc::new(tokio::sync::Notify::new());
    let release_first_feedback_hook = Arc::clone(&release_first_feedback);

    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        affinity,
        format!("{}/backend-api", upstream.uri()),
        leases,
    );
    let two_account_scope = scope_for_accounts(
        &[FIRST, SECOND],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );

    // 1. 建连后若原通话账号进入额度耗尽，即使池内有空闲账号且亲和为 Preferred，feedback/complete 也必须钉住原账号失败而不误投另一账号
    let (call_owner, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-000000000010")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, two_account_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("establish call on owner");
    let owner_record = store.account(&call_owner).expect("owner account");
    store
        .apply_quota_access(QuotaAccessChange {
            account_id: owner_record.id().clone(),
            expected_revision: owner_record.revision(),
            state: QuotaState::exhausted(QuotaEvidence::UsageLimitReached, SystemTime::now(), None),
        })
        .await
        .expect("exhaust owner account");

    let pinned_err = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-000000000010"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, two_account_scope, AccountAffinity::Preferred),
    )
    .await
    .expect_err("feedback must stay pinned to exhausted call owner");
    assert_eq!(
        pinned_err.kind(),
        ProviderErrorKind::AccountPoolQuotaExhausted
    );
    assert!(
        upstream
            .received_requests()
            .await
            .expect("received requests")
            .iter()
            .all(
                |req| req.url.path() != "/backend-api/conversation/voice/skydive/feedback/complete"
            )
    );

    // 2. 并发重拨版本隔离：在单健康账号池上，上一通慢返回的 feedback/complete 不能误删同一会话已新建的第二通活跃占用
    let idle_account = if call_owner == FIRST { SECOND } else { FIRST };
    let single_scope = scope_for_accounts(
        &[idle_account],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );

    let (first_call_acct, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-000000000020")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("call 1 on idle_account");
    assert_eq!(first_call_acct, idle_account);

    let entered_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let entered_flag = Arc::clone(&entered_once);
    Mock::given(method("POST"))
        .and(path(
            "/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(move |_: &wiremock::Request| {
            feedback_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ResponseTemplate::new(204)
        })
        .mount(&upstream)
        .await;
    // 用带可控挂起的自定义 TCP 上游精确拦截第一通 feedback/complete 的响应返回时机
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind barrier upstream");
    let barrier_addr = listener.local_addr().expect("barrier addr");
    let barrier_server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let entered = Arc::clone(&entered_flag);
            let notify_entered = Arc::clone(&first_feedback_entered_hook);
            let wait_release = Arc::clone(&release_first_feedback_hook);
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0_u8; 4096];
                let n = socket.read(&mut buf).await.expect("read http request");
                let head = String::from_utf8_lossy(&buf[..n]);
                if head.starts_with("POST /realtime/sd ") {
                    let body = "v=0\r\n";
                    let resp = format!(
                        "HTTP/1.1 201 Created\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    socket
                        .write_all(resp.as_bytes())
                        .await
                        .expect("write realtime/sd");
                } else {
                    if !entered.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        notify_entered.notify_waiters();
                        wait_release.notified().await;
                    }
                    let resp = "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";
                    socket
                        .write_all(resp.as_bytes())
                        .await
                        .expect("write feedback 204");
                }
            });
        }
    });

    let barrier_store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&barrier_store, FIRST, Some("pro")).await;
    let barrier_affinity = Arc::new(MemorySessionAffinity::default());
    let barrier_provider = provider_with_affinity_and_base_url_and_leases(
        &barrier_store,
        Arc::clone(&barrier_affinity),
        format!("http://{barrier_addr}/backend-api"),
        Arc::new(TestLeaseCoordinator::default()),
    );
    let barrier_scope = scope_for_accounts(
        &[FIRST],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );

    execute_skydive(
        &barrier_provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-000000000021")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, barrier_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("barrier call 1");

    let provider_slow_fb = Arc::clone(&barrier_provider);
    let scope_slow_fb = barrier_scope.clone();
    let slow_feedback = tokio::spawn(async move {
        execute_skydive(
            &provider_slow_fb,
            skydive_request(
                "skydive-feedback-complete",
                None,
                &[
                    ("session-id", b"0195f3c0-0000-7000-8000-000000000021"),
                    ("content-type", b"application/json"),
                ],
                Bytes::from_static(b"{}"),
            ),
            attempt_for(KEY_A, scope_slow_fb, AccountAffinity::Strict),
        )
        .await
    });

    // 等待第一通 feedback 已经发往上游但尚未收到 204，此时同一会话立即重拨建立第二通活跃占用
    first_feedback_entered.notified().await;
    execute_skydive(
        &barrier_provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-000000000021")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, barrier_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("barrier call 2 redial while call 1 feedback in flight");

    // 旧挂断的关闭记录首次读取失败，重试本地释放也不能清掉后发通话
    barrier_affinity
        .fail_resource_read_at
        .store(1, std::sync::atomic::Ordering::Relaxed);
    release_first_feedback.notify_waiters();
    let (_, fb1_status, _, _) = slow_feedback
        .await
        .expect("join slow feedback")
        .expect("slow feedback 204");
    assert_eq!(fb1_status, Some(204));

    // 第一通反馈不应误删第二通的新占用，因此另一会话此时建连仍必须收到 503 容量繁忙
    let still_occupied = execute_skydive(
        &barrier_provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_B, barrier_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect_err("call 2 occupancy must survive call 1 delayed feedback");
    assert_eq!(
        still_occupied.kind(),
        ProviderErrorKind::AccountCapacityUnavailable
    );

    // 提交第二通反馈后，新占用正常释放，另一会话即可成功建连
    execute_skydive(
        &barrier_provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-000000000021"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, barrier_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("call 2 feedback");
    execute_skydive(
        &barrier_provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_B, barrier_scope, AccountAffinity::Strict),
    )
    .await
    .expect("key_b succeeds after call 2 feedback");
    barrier_server.abort();
}

#[tokio::test]
async fn skydive_attempt_session_rewrite_preserves_renegotiation_and_busy_check_skips_rpm() {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("pro")).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let leases = Arc::new(TestLeaseCoordinator::default());
    leases.enable_rpm_enforcement();
    let upstream = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(ResponseTemplate::new(204))
        .mount(&upstream)
        .await;

    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("{}/backend-api", upstream.uri()),
        Arc::clone(&leases),
    );
    let scope = scope_for_accounts(
        &[FIRST],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let rewriter: Arc<dyn MiddlewarePlan> = Arc::new(AttemptSessionRewriter {
        session_id: b"0195f3c0-0000-7000-8000-000000000099",
    });

    // 账号 RPM 上限设为 2：首通建连消耗 1 次 RPM，Stage::Attempt 注入稳定 Session-Id
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            scope.clone(),
            AccountAffinity::Strict,
            2,
            Some(Arc::clone(&rewriter)),
        ),
    )
    .await
    .expect("initial call with attempt session rewrite");
    assert_eq!(leases.requests.lock().expect("lease requests").len(), 1);

    // 其他会话探测到账号被占用时必须在领取租约前排除，不消耗原账号的第 2 个 RPM 名额
    let busy_err = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_with_middleware_and_rpm(KEY_B, scope.clone(), AccountAffinity::Strict, 2, None),
    )
    .await
    .expect_err("foreign session blocked before lease acquisition");
    assert_eq!(
        busy_err.kind(),
        ProviderErrorKind::AccountCapacityUnavailable
    );
    assert_eq!(
        leases.requests.lock().expect("lease requests").len(),
        1,
        "pre-lease occupancy rejection must not acquire a scheduling lease or consume RPM"
    );

    // 同一客户端不带入口 Session-Id 重协商，选号前识别 ingress_session 并在 Stage::Attempt 后匹配 effective_session，正常使用第 2 个 RPM 名额
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\na=renegotiate\r\n"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            scope.clone(),
            AccountAffinity::Strict,
            2,
            Some(Arc::clone(&rewriter)),
        ),
    )
    .await
    .expect("renegotiation with attempt session rewrite succeeds within rpm=2");
    assert_eq!(leases.requests.lock().expect("lease requests").len(), 2);

    // 新一分钟窗口内，同一客户端不带入口 Session-Id 提交 feedback/complete 同样命中原账号并释放占用
    leases.reset_rpm_window();
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[("content-type", b"application/json")],
            Bytes::from_static(b"{}"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            scope.clone(),
            AccountAffinity::Strict,
            2,
            Some(rewriter),
        ),
    )
    .await
    .expect("feedback/complete with attempt session rewrite");

    // 直传 T 建连后，重协商与挂断的入站会话都可能变化，只有 Attempt 能把它们还原到 T
    let target = b"0195f3c0-0000-7000-8000-0000000000f1" as &[u8];
    let other = b"0195f3c0-0000-7000-8000-0000000000f2" as &[u8];
    let dial = |headers: &[(&str, &[u8])]| {
        skydive_request(
            "skydive-realtime-sd",
            None,
            headers,
            Bytes::from_static(b"v=0\r\n"),
        )
    };
    let hangup = || {
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[("session-id", other)],
            Bytes::from_static(b"{}"),
        )
    };
    execute_skydive(
        &provider,
        dial(&[("session-id", target)]),
        attempt_with_middleware_and_rpm(KEY_B, scope.clone(), AccountAffinity::Strict, 2, None),
    )
    .await
    .expect("key_b succeeds after rewritten session feedback releases occupancy");

    let rewrite = |key: &str, session_id| {
        attempt_with_middleware_and_rpm(
            key,
            scope.clone(),
            AccountAffinity::Strict,
            0,
            Some(Arc::new(AttemptSessionRewriter { session_id })),
        )
    };
    let initial_bindings = affinity.binding_count();
    let before = leases.requests.lock().expect("lease requests").len();
    for request in [dial(&[]), hangup()] {
        let blocked = execute_skydive(&provider, request, rewrite(KEY_A, target))
            .await
            .expect_err("another key must not borrow the occupied account");
        assert_eq!(
            blocked.kind(),
            ProviderErrorKind::AccountCapacityUnavailable
        );
    }
    assert_eq!(
        leases.requests.lock().expect("lease requests").len(),
        before
    );
    for request in [dial(&[]), hangup()] {
        let blocked = execute_skydive(
            &provider,
            request,
            attempt_for(KEY_B, scope.clone(), AccountAffinity::Strict),
        )
        .await
        .expect_err("without Attempt a different session remains ineligible before leasing");
        assert_eq!(
            blocked.kind(),
            ProviderErrorKind::AccountCapacityUnavailable
        );
    }
    assert_eq!(
        leases.requests.lock().expect("lease requests").len(),
        before
    );
    let sent = upstream.received_requests().await.expect("received").len();
    for request in [dial(&[]), hangup()] {
        let blocked = execute_skydive(&provider, request, rewrite(KEY_B, other))
            .await
            .expect_err("a different effective session must remain blocked");
        assert_eq!(
            blocked.kind(),
            ProviderErrorKind::AccountCapacityUnavailable
        );
    }
    assert_eq!(
        upstream.received_requests().await.expect("received").len(),
        sent
    );
    assert_eq!(affinity.binding_count(), initial_bindings);
    let before = leases.requests.lock().expect("lease requests").len();
    let ice = execute_skydive(&provider, dial(&[]), rewrite(KEY_B, target)).await;
    let feedback = execute_skydive(&provider, hangup(), rewrite(KEY_B, target)).await;
    assert_eq!(ice.expect("rewrite missing ingress to T").1, Some(201));
    assert_eq!(
        feedback.expect("rewrite alternate ingress to T").1,
        Some(204)
    );
    assert_eq!(
        leases.requests.lock().expect("lease requests").len(),
        before + 2
    );
    assert_eq!(affinity.binding_count(), initial_bindings);
    assert_eq!(affinity.skydive_active_resource_count(), 0);
}

#[tokio::test]
async fn skydive_late_renegotiation_does_not_resurrect_ended_call_and_preferred_switch_releases_old_account()
 {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("plus")).await;
    seed_oauth_with_plan(&store, SECOND, Some("pro")).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let leases = Arc::new(TestLeaseCoordinator::default());

    let reneg_entered = Arc::new(tokio::sync::Notify::new());
    let release_reneg = Arc::new(tokio::sync::Notify::new());
    let reneg_entered_hook = Arc::clone(&reneg_entered);
    let release_reneg_hook = Arc::clone(&release_reneg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind renegotiation barrier upstream");
    let barrier_addr = listener.local_addr().expect("renegotiation barrier addr");
    let barrier_server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let notify_entered = Arc::clone(&reneg_entered_hook);
            let wait_release = Arc::clone(&release_reneg_hook);
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut raw = Vec::with_capacity(1024);
                let mut chunk = [0_u8; 1024];
                let mut expected_total = None;
                loop {
                    let n = socket.read(&mut chunk).await.expect("read http request");
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none()
                        && let Some(header_end) =
                            raw.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        let body_start = header_end + 4;
                        let head = String::from_utf8_lossy(&raw[..header_end]);
                        let content_len = head
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        expected_total = Some(body_start + content_len);
                    }
                    if expected_total.is_some_and(|total| raw.len() >= total) {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&raw);
                if text.contains("truncate-body") || text.contains("hold-body") {
                    socket.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 100\r\nConnection: close\r\n\r\nx")
                        .await.expect("write partial success");
                    if text.contains("hold-body") {
                        let _ = socket.read(&mut chunk).await;
                    }
                    return;
                }
                if text.starts_with("POST /realtime/sd ") {
                    let body = if text.contains("a=delayed-reneg") {
                        notify_entered.notify_one();
                        wait_release.notified().await;
                        "v=0\r\na=answer-delayed\r\n"
                    } else {
                        "v=0\r\na=answer\r\n"
                    };
                    let resp = format!(
                        "HTTP/1.1 201 Created\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    socket
                        .write_all(resp.as_bytes())
                        .await
                        .expect("write realtime/sd");
                } else {
                    socket
                        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                        .await
                        .expect("write feedback 204");
                }
            });
        }
    });

    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("http://{barrier_addr}/backend-api"),
        Arc::clone(&leases),
    );

    // 1. 单账号池验证：重协商已进入上游飞行期间 feedback/complete 释放通话，随后放行重协商返回 201 不得重建僵尸占用
    let single_scope = scope_for_accounts(
        &[FIRST],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let session_headers = [(
        "session-id",
        b"0195f3c0-0000-7000-8000-0000000000c1" as &[u8],
    )];
    // 服务端只写出响应头和首字节，客户端在主归属写入时丢弃尚未读完的响应
    let mut dial = Arc::clone(&provider)
        .execute(
            skydive_request(
                "skydive-realtime-sd",
                None,
                &session_headers,
                Bytes::from_static(b"hold-body"),
            ),
            attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Strict),
        )
        .await
        .expect("reserve call");
    let (written, resume) = affinity.after_resource_create.arm();
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::select! {
            () = written.notified() => {}
            _ = dial.next() => panic!("response body should still be pending"),
        }
    })
    .await
    .expect("owner was not published after headers");
    drop(dial);
    resume.notify_one();
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &session_headers,
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("hang up after caller cancellation");
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 两次均已收到成功响应头，只让正文在传输中断开
    for (endpoint, remaining) in [("skydive-realtime-sd", 2), ("skydive-feedback-complete", 0)] {
        let error = execute_skydive(
            &provider,
            skydive_request(
                endpoint,
                None,
                &session_headers,
                Bytes::from_static(b"truncate-body"),
            ),
            attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Strict),
        )
        .await
        .expect_err("truncated response must not reach the caller as a success");
        assert_eq!(
            affinity.skydive_active_resource_count(),
            remaining,
            "{endpoint}"
        );
        assert!(error.retry_is_prohibited(), "{endpoint}");
    }

    execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &session_headers,
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("initial call on first");

    let provider_for_reneg = Arc::clone(&provider);
    let scope_for_reneg = single_scope.clone();
    let delayed_reneg = tokio::spawn(async move {
        let headers = [(
            "session-id",
            b"0195f3c0-0000-7000-8000-0000000000c1" as &[u8],
        )];
        execute_skydive(
            &provider_for_reneg,
            skydive_request(
                "skydive-realtime-sd",
                None,
                &headers,
                Bytes::from_static(b"v=0\r\na=delayed-reneg\r\n"),
            ),
            attempt_for(KEY_A, scope_for_reneg, AccountAffinity::Strict),
        )
        .await
    });

    reneg_entered.notified().await;
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-0000000000c1"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("hangup feedback completes while renegotiation is still in flight");

    release_reneg.notify_one();
    let (_, _, _, reneg_body) = delayed_reneg
        .await
        .expect("join delayed renegotiation")
        .expect("delayed renegotiation response");
    assert_eq!(reneg_body, b"v=0\r\na=answer-delayed\r\n".as_slice());

    // 迟到重协商不得复活已结束的占用，KEY_B 应立即可用 FIRST 建连且随后正常释放
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-0000000000c2")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_B, single_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("key_b immediately claims single account without ghost occupancy");
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-0000000000c2"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_B, single_scope, AccountAffinity::Strict),
    )
    .await
    .expect("key_b releases call");

    // 2. 双账号 Preferred 亲和验证：原账号并发临时满载导致同一 Session-Id 切到新账号建连成功后，必须清理原账号上的旧活跃占用
    let dual_scope = scope_for_accounts(
        &[FIRST, SECOND],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let session_id = b"0195f3c0-0000-7000-8000-0000000000d1" as &[u8];
    leases.enable_rpm_enforcement();
    let preferred_attempt = || {
        attempt_with_middleware_and_rpm(
            KEY_A,
            dual_scope.clone(),
            AccountAffinity::Preferred,
            1,
            Some(Arc::new(AttemptSessionRewriter { session_id })),
        )
    };
    let dial = |body| skydive_request("skydive-realtime-sd", None, &[], Bytes::from_static(body));
    let (initial_owner, _, _, _) =
        execute_skydive(&provider, dial(b"v=0\r\n"), preferred_attempt())
            .await
            .expect("initial preferred call");
    let other_account = if initial_owner == FIRST {
        SECOND
    } else {
        FIRST
    };
    let initial_owner_id = ProviderAccountId::new(&initial_owner).expect("initial owner id");

    // 模拟普通并发请求临时占满原通话账号槽位，使 Preferred 亲和下的新 realtime/sd 切到另一空闲账号
    leases
        .busy_accounts
        .lock()
        .expect("busy accounts")
        .insert(initial_owner_id.clone());
    leases.reset_rpm_window();
    let (switched_owner, _, _, _) =
        execute_skydive(&provider, dial(b"v=0\r\na=switch\r\n"), preferred_attempt())
            .await
            .expect("preferred call switches to idle account");
    assert_eq!(switched_owner, other_account);

    leases
        .busy_accounts
        .lock()
        .expect("busy accounts")
        .remove(&initial_owner_id);
    leases.reset_rpm_window();
    // 客户端直传生效会话重协商后，原入站别名仍应一次命中同一通话
    let (direct, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", session_id)],
            Bytes::from_static(b"v=0\r\na=direct-ice\r\n"),
        ),
        attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("renegotiate with the effective session");
    assert_eq!(direct, switched_owner);
    let before = leases.requests.lock().expect("lease requests").len();
    let (renegotiated, _, _, _) = execute_skydive(
        &provider,
        dial(b"v=0\r\na=ice-restart\r\n"),
        preferred_attempt(),
    )
    .await
    .expect("renegotiate on the escaped owner");
    assert_eq!(renegotiated, switched_owner);
    assert_eq!(
        leases.requests.lock().expect("lease requests").len(),
        before + 1
    );

    // 原账号的旧占用应已释放，允许其他会话立即使用
    let old_owner_only_scope = scope_for_accounts(
        &[initial_owner.as_str()],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-0000000000d2")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_B, old_owner_only_scope, AccountAffinity::Strict),
    )
    .await
    .expect("superseded old account occupancy must be cleared upon preferred switch");

    // 原会话挂断反馈应准确钉死并释放新接管的账号
    let (feedback_account, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", session_id),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, dual_scope, AccountAffinity::Preferred),
    )
    .await
    .expect("feedback completes on switched owner");
    assert_eq!(feedback_account, switched_owner);
    barrier_server.abort();
}

#[tokio::test]
async fn skydive_feedback_follows_the_effective_owner_when_alias_sync_fails_on_switch() {
    let store = Arc::new(MemoryAccountStore::default());
    for account in [FIRST, SECOND] {
        seed_oauth_with_plan(&store, account, Some("pro")).await;
    }
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let leases = Arc::new(TestLeaseCoordinator::default());
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("{}/backend-api", server.uri()),
        Arc::clone(&leases),
    );
    let scope = scope_for_accounts(
        &[FIRST, SECOND],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let attempt = || {
        attempt_with_middleware_and_rpm(
            KEY_A,
            scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(Arc::new(AttemptSessionRewriter {
                session_id: b"0195f3c0-0000-7000-8000-0000000000d3",
            })),
        )
    };
    let dial = || {
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        )
    };
    let (original, _, _, _) = execute_skydive(&provider, dial(), attempt())
        .await
        .expect("initial call");
    let original = ProviderAccountId::new(original).expect("first owner");
    leases
        .busy_accounts
        .lock()
        .expect("busy")
        .insert(original.clone());
    let mut switching = Arc::clone(&provider)
        .execute(dial(), attempt())
        .await
        .expect("switch while busy");
    let active = switching.metadata().provider_account_id().clone();
    assert_ne!(original, active);
    let (established, publish) = affinity.after_resource_replace.arm();
    let task = tokio::spawn(async move {
        while let Some(event) = switching.next().await {
            event.expect("alias failure does not undo a published call");
        }
    });
    established.notified().await;
    let (published, verify) = affinity.after_resource_replace.arm();
    publish.notify_one();
    published.notified().await;
    // 主归属写入后的挂断记录和占用读取正常，仅让随后同步别名的读取失败
    affinity
        .fail_resource_read_at
        .store(3, std::sync::atomic::Ordering::Relaxed);
    verify.notify_one();
    task.await.expect("join switched call");
    leases.busy_accounts.lock().expect("busy").remove(&original);
    let before = leases.requests.lock().expect("requests").len();
    let (released, status, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[],
            Bytes::from_static(b"{}"),
        ),
        attempt(),
    )
    .await
    .expect("release by the original ingress");
    assert_eq!(status, Some(204));
    assert_eq!(
        released,
        active.as_str(),
        "stale alias cannot override the effective owner"
    );
    assert_eq!(leases.requests.lock().expect("requests").len(), before + 1);
    assert_eq!(affinity.skydive_active_resource_count(), 0);
}

#[tokio::test]
async fn skydive_same_call_renegotiation_overlap_and_shared_ingress_rewrite_and_attempt_reject_rollback()
 {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("plus")).await;
    seed_oauth_with_plan(&store, SECOND, Some("pro")).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let leases = Arc::new(TestLeaseCoordinator::default());
    let upstream = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(
            ResponseTemplate::new(201)
                .insert_header("content-type", "application/sdp")
                .set_body_raw("v=0\r\na=answer\r\n", "application/sdp"),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(ResponseTemplate::new(204))
        .mount(&upstream)
        .await;

    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("{}/backend-api", upstream.uri()),
        Arc::clone(&leases),
    );
    let single_scope = scope_for_accounts(
        &[FIRST],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );

    // 1. Stage::Attempt 短路拒绝未调用 terminal 时，60 秒预占必须在 execute_skydive 返回前同步确定性回滚
    let rejecter: Arc<dyn MiddlewarePlan> = Arc::new(AttemptShortCircuitRejecter);
    let rejected = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            single_scope.clone(),
            AccountAffinity::Strict,
            0,
            Some(rejecter),
        ),
    )
    .await
    .expect_err("short-circuit attempt middleware rejects");
    assert_eq!(rejected.kind(), ProviderErrorKind::RequestPolicyDenied);
    assert_eq!(
        affinity.skydive_active_resource_count(),
        0,
        "reservation must be rolled back deterministically before execute_skydive returns"
    );

    // 2. 挂断前已经认领原通话的重协商，在挂断等待 Attempt 时完成，仍须随原通话释放
    let overlap_headers = [(
        "session-id",
        b"0195f3c0-0000-7000-8000-0000000000e1" as &[u8],
    )];
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &overlap_headers,
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("initial overlap call");

    let mut ice = Arc::clone(&provider)
        .execute(
            skydive_request(
                "skydive-realtime-sd",
                None,
                &overlap_headers,
                Bytes::from_static(b"v=0\r\na=reneg-before-fb-204\r\n"),
            ),
            attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Strict),
        )
        .await
        .expect("claim the active call before feedback");
    assert_eq!(affinity.skydive_active_resource_count(), 2);

    let provider_for_fb = Arc::clone(&provider);
    let scope_for_fb = single_scope.clone();
    let fb_entered = Arc::new(tokio::sync::Notify::new());
    let fb_release = Arc::new(tokio::sync::Notify::new());
    let barrier_attempt: Arc<dyn MiddlewarePlan> = Arc::new(AttemptBarrierPassthrough {
        rewrite: None,
        entered: Arc::clone(&fb_entered),
        release: Arc::clone(&fb_release),
    });
    let in_flight_feedback = tokio::spawn(async move {
        execute_skydive(
            &provider_for_fb,
            skydive_request(
                "skydive-feedback-complete",
                None,
                &[
                    ("session-id", b"0195f3c0-0000-7000-8000-0000000000e1"),
                    ("content-type", b"application/json"),
                ],
                Bytes::from_static(b"{\"mode\":\"slow-overlap\"}"),
            ),
            attempt_with_middleware_and_rpm(
                KEY_A,
                scope_for_fb,
                AccountAffinity::Strict,
                0,
                Some(barrier_attempt),
            ),
        )
        .await
    });

    fb_entered.notified().await;
    while let Some(event) = ice.next().await {
        event.expect("in-flight ICE completes during feedback");
    }
    drop(ice);
    assert_eq!(affinity.skydive_active_resource_count(), 2);

    fb_release.notify_one();
    in_flight_feedback
        .await
        .expect("join feedback")
        .expect("feedback 204 after same-call renegotiation");
    assert_eq!(
        affinity.skydive_active_resource_count(),
        0,
        "feedback must release the original call and owner after the in-flight ICE response"
    );

    execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-0000000000e2")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_B, single_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("key_b claims account after overlapped feedback release");
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-0000000000e2"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_B, single_scope, AccountAffinity::Strict),
    )
    .await
    .expect("key_b cleanup");

    // 3. 同一 Client Key 下两路无显式入口 Session-Id 的请求由 Stage::Attempt 分别注入 S_1 与 S_2 时，S_2 建连绝不能误删 S_1 的活跃通话占用与归属
    let dual_scope = scope_for_accounts(
        &[FIRST, SECOND],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let rewriter_s1: Arc<dyn MiddlewarePlan> = Arc::new(AttemptSessionRewriter {
        session_id: b"0195f3c0-0000-7000-8000-0000000000f1",
    });
    let rewriter_s2: Arc<dyn MiddlewarePlan> = Arc::new(AttemptSessionRewriter {
        session_id: b"0195f3c0-0000-7000-8000-0000000000f2",
    });

    let (acct_s1, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            dual_scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(rewriter_s1),
        ),
    )
    .await
    .expect("s1 call on first account");

    // 不将 acct_s1 标为 lease busy：acct_s1 仍有正常 HTTP 调度余量时，无入站头 S_2 首拨在 Stage::Attempt 改写后
    // 必须自动释放试探命中的 acct_s1 并重选空闲 acct_s2 建连，随后无入站头 S_2 重协商也必须准确重定位到 acct_s2
    let (acct_s2, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            dual_scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(Arc::clone(&rewriter_s2)),
        ),
    )
    .await
    .expect("s2 call relocates to idle second account without busy workaround");
    assert_ne!(acct_s1, acct_s2);

    let (reneg_s2_acct, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\na=reneg-s2\r\n"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            dual_scope.clone(),
            AccountAffinity::Strict,
            0,
            Some(rewriter_s2),
        ),
    )
    .await
    .expect("headerless s2 renegotiation relocates to acct_s2");
    assert_eq!(reneg_s2_acct, acct_s2);

    // acct_s1 上的 S_1 活跃占用必须保持完好，KEY_B 在仅含 acct_s1 的范围内仍须被占用拦截
    let acct_s1_only_scope = scope_for_accounts(
        &[acct_s1.as_str()],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let s1_still_active = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_B, acct_s1_only_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect_err("s1 occupancy on acct_s1 must survive s2 creation on acct_s2");
    assert_eq!(
        s1_still_active.kind(),
        ProviderErrorKind::AccountCapacityUnavailable
    );

    // S_2 即使不带入站 Session-Id、仅靠 Stage::Attempt 注入 S_2，在 Strict 亲和与默认入站亲和偏向 acct_s1 的情况下，
    // feedback/complete 也必须在 Stage::Attempt 后将租约重定位到真实通话归属账号 acct_s2 并释放 acct_s2，且不触碰 acct_s1 上的 S_1
    let rewriter_s2_fb: Arc<dyn MiddlewarePlan> = Arc::new(AttemptSessionRewriter {
        session_id: b"0195f3c0-0000-7000-8000-0000000000f2",
    });
    let (s2_fb_acct, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[("content-type", b"application/json")],
            Bytes::from_static(b"{}"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            dual_scope.clone(),
            AccountAffinity::Strict,
            0,
            Some(rewriter_s2_fb),
        ),
    )
    .await
    .expect("headerless s2 feedback relocates to acct_s2 after attempt rewrite");
    assert_eq!(s2_fb_acct, acct_s2);

    let acct_s2_only_scope = scope_for_accounts(
        &[acct_s2.as_str()],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-0000000000f9")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_B, acct_s2_only_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("acct_s2 released after relocated s2 feedback");
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-0000000000f9"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_B, acct_s2_only_scope, AccountAffinity::Strict),
    )
    .await
    .expect("cleanup key_b on acct_s2");

    // S_1 主归属索引同样完好，携带 S_1 的 feedback/complete 准确钉死并释放 acct_s1
    let (s1_fb_acct, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-0000000000f1"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("s1 feedback completes on acct_s1");
    assert_eq!(s1_fb_acct, acct_s1);

    execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-0000000000fa")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_B, acct_s1_only_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("acct_s1 available after s1 feedback");
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-0000000000fa"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_B, acct_s1_only_scope, AccountAffinity::Strict),
    )
    .await
    .expect("cleanup key_b on acct_s1");

    // 4. 主归属域与入站别名域物理隔离：一路保持入站 S -> 生效 S，另一路共用入站 S 但经 Stage::Attempt 改写为 T 时，
    // T 的入站别名写入绝不能删除 S 的主归属，两路挂断反馈均须准确命中各自通话账号并完整释放
    let shared_s = b"0195f3c0-0000-7000-8000-0000000000fb";
    let rewritten_t = b"0195f3c0-0000-7000-8000-0000000000fc";
    let (acct_keep_s, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", shared_s)],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("call keeping session S");

    let rewriter_to_t: Arc<dyn MiddlewarePlan> = Arc::new(AttemptSessionRewriter {
        session_id: rewritten_t,
    });
    let (acct_rewritten_t, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", shared_s)],
            Bytes::from_static(b"v=0\r\na=account\r\n"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            dual_scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(Arc::clone(&rewriter_to_t)),
        ),
    )
    .await
    .expect("call rewritten from S to T relocates to second account");
    assert_ne!(acct_keep_s, acct_rewritten_t);

    let sent = upstream.received_requests().await.expect("requests");
    let final_offer = sent.last().expect("rewritten offer");
    assert_eq!(final_offer.headers["x-attempt-account"], acct_rewritten_t);
    assert_eq!(
        final_offer.body,
        format!("v=0\r\na={acct_rewritten_t}\r\n").as_bytes()
    );

    let (fb_keep_s_acct, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", shared_s),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("feedback for S preserves primary owner on acct_keep_s");
    assert_eq!(fb_keep_s_acct, acct_keep_s);

    let (fb_rewritten_t_acct, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", shared_s),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            dual_scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(Arc::clone(&rewriter_to_t)),
        ),
    )
    .await
    .expect("feedback for S->T resolves T owner on acct_rewritten_t");
    assert_eq!(fb_rewritten_t_acct, acct_rewritten_t);
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 反向顺序：先建连入站 S -> Stage::Attempt 改写 T，随后未触发改写的 S -> S 首拨不得误复用 T 的通话槽，
    // 也不得在无活跃 S 通话的挂断请求中误伤 T；此外 x-session-id 提示头在 Preferred 临时满载逃逸下不得误报 SessionBound
    let (acct_t_first, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", shared_s)],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            dual_scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(Arc::clone(&rewriter_to_t)),
        ),
    )
    .await
    .expect("S->T established first");

    let (acct_s_second, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", shared_s)],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("unrewritten S->S dial relocates away from S->T account");
    assert_ne!(acct_t_first, acct_s_second);

    let (fb_s_second, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", shared_s),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("unrewritten S->S feedback hits acct_s_second");
    assert_eq!(fb_s_second, acct_s_second);

    // S 已释放、仅剩 S->T 在线时，另一未改写的 S->S 挂断反馈必须避开仍被 T 占用的 acct_t_first，绝不误释放 T
    let (stray_s_fb_acct, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", shared_s),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("stray unrewritten S->S feedback relocates to idle account instead of touching S->T");
    assert_eq!(stray_s_fb_acct, acct_s_second);

    let (fb_t_first, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", shared_s),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            dual_scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(rewriter_to_t),
        ),
    )
    .await
    .expect("S->T feedback still pins and releases acct_t_first");
    assert_eq!(fb_t_first, acct_t_first);
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // x-session-id 属于 selection_hint，Preferred 亲和下主账号临时满载逃逸到空闲账号时不得触发 SessionBound 误拒
    let hint_headers = [("x-session-id", b"x-hint-skydive-escape" as &[u8])];
    let (hint_primary, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &hint_headers,
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("initial x-session-id call");
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("x-session-id", b"x-hint-skydive-escape"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("release initial x-session-id call");

    let hint_primary_id = ProviderAccountId::new(&hint_primary).expect("hint primary id");
    leases
        .busy_accounts
        .lock()
        .expect("busy accounts")
        .insert(hint_primary_id.clone());
    let (hint_escaped, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &hint_headers,
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("x-session-id Preferred escape succeeds when primary account is lease-busy");
    assert_ne!(hint_escaped, hint_primary);
    leases
        .busy_accounts
        .lock()
        .expect("busy accounts")
        .remove(&hint_primary_id);

    // 主账号并发恢复空闲后（即使 session-binding 仍指向 hint_primary），正在 hint_escaped 上活跃的通话发起 ICE 重协商仍必须钉住 hint_escaped，
    // 绝不能因 Preferred 主绑定切回 hint_primary 打断现有通话
    let (hint_reneg, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &hint_headers,
            Bytes::from_static(b"v=0\r\na=reneg-keep-escaped\r\n"),
        ),
        attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("Preferred ICE renegotiation stays pinned to active call account");
    assert_eq!(hint_reneg, hint_escaped);

    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("x-session-id", b"x-hint-skydive-escape"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("release escaped x-session-id call");
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 5. 多路共享入站 S0 -> T1 / S0 -> T2 并发后挂断其中一路 T1，入站别名列表自动收敛回单条快路径：
    // 后续单路 T3 建连与挂断仅申请 1 次调度租约（不会退化为永久 Ambiguous 盲选消耗错误账号租约）
    let rewriter_t1: Arc<dyn MiddlewarePlan> = Arc::new(AttemptSessionRewriter {
        session_id: b"0195f3c0-0000-7000-8000-0000000000fd",
    });
    let rewriter_t2: Arc<dyn MiddlewarePlan> = Arc::new(AttemptSessionRewriter {
        session_id: b"0195f3c0-0000-7000-8000-0000000000fe",
    });
    let (acct_t1, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            dual_scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(Arc::clone(&rewriter_t1)),
        ),
    )
    .await
    .expect("T1 call");
    let (acct_t2, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            dual_scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(Arc::clone(&rewriter_t2)),
        ),
    )
    .await
    .expect("T2 call");
    assert_ne!(acct_t1, acct_t2);

    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[("content-type", b"application/json")],
            Bytes::from_static(b"{}"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            dual_scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(rewriter_t1),
        ),
    )
    .await
    .expect("T1 feedback shrinks ingress aliases back to single entry [T2]");

    // 此时入站别名已收敛回唯一条目 [T2]，即使默认会话亲和绑定在 acct_t1，T2 的无头挂断也能在初选直接单次命中 acct_t2（仅 1 次租约申请）
    let leases_before_t2_fb = leases.requests.lock().expect("lease requests").len();
    let (t2_fb_acct, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[("content-type", b"application/json")],
            Bytes::from_static(b"{}"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            dual_scope,
            AccountAffinity::Preferred,
            0,
            Some(rewriter_t2),
        ),
    )
    .await
    .expect("T2 feedback pins acct_t2 directly after ingress alias recovery");
    assert_eq!(t2_fb_acct, acct_t2);
    assert_eq!(
        leases.requests.lock().expect("lease requests").len(),
        leases_before_t2_fb + 1,
        "recovered single-entry ingress alias must pin owner directly in 1 lease acquisition"
    );
    assert_eq!(affinity.skydive_active_resource_count(), 0);
}

fn queued_skydive_attempt(
    client: &str,
    scope: Arc<FrozenAccountScope>,
    middleware: Option<Arc<dyn MiddlewarePlan>>,
) -> AttemptContext {
    AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new("req_skydive_queue").expect("request id"),
            ClientApiKeyId::new(client).expect("client key id"),
        )
        .with_middleware(
            middleware.map(freeze_skydive_attempt),
            Arc::from([]),
            "/v1/openai/realtime/sd".to_owned(),
            ClientTransport::HttpJson,
        ),
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(30),
        account_policy()
            .with_queue(gateway_core::concurrency::ConcurrencyQueuePolicy {
                max_waiting: 1,
                timeout: Duration::from_secs(2),
            })
            .with_switch_account_on_queue_failure(false),
        AccountAttemptContext::new(BTreeSet::new(), None, None).with_account_scope(scope),
        None,
        CancellationToken::new(),
    )
}

#[tokio::test(start_paused = true)]
async fn skydive_queue_rechecks_call_occupancy_when_another_account_stays_busy() {
    let store = Arc::new(MemoryAccountStore::default());
    for (id, weight) in [(FIRST, 100), (SECOND, 10)] {
        seed_oauth_with_plan(&store, id, Some("pro")).await;
        store.set_scheduling(
            id,
            None,
            gateway_core::account::AccountWeight::new(weight).expect("weight"),
        );
    }
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .expect(22)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(|request: &wiremock::Request| {
            ResponseTemplate::new(if request.body == br#"{"fail":true}"# {
                503
            } else {
                204
            })
        })
        .expect(20)
        .mount(&server)
        .await;
    let leases = Arc::new(TestLeaseCoordinator::default());
    let affinity = Arc::new(MemorySessionAffinity::default());
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("{}/backend-api", server.uri()),
        Arc::clone(&leases),
    );
    let scope = |ids: &[&str]| {
        scope_for_accounts(ids, GroupPermissions::default(), AccountModelAccess::all())
    };
    let first = || attempt_for(KEY_A, scope(&[FIRST]), AccountAffinity::Strict);
    let dial = || {
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        )
    };
    let feedback = || {
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[],
            Bytes::from_static(b"{}"),
        )
    };
    leases
        .busy_accounts
        .lock()
        .expect("busy")
        .insert(ProviderAccountId::new(SECOND).expect("second"));
    for (client, race) in [(KEY_B, false), (KEY_C, true)] {
        leases.requests.lock().expect("requests").clear();
        let attempt = queued_skydive_attempt(client, scope(&[FIRST, SECOND]), None);
        let mut waiting = Box::pin(execute_skydive(&provider, dial(), attempt));
        // 分别在选号前、检查占用后但取得租约前，让另一会话抢占首选账号
        let barrier = race.then(|| leases.before_scheduling_acquire.arm());
        if let Some((entered, _)) = &barrier {
            assert!(futures::poll!(&mut waiting).is_pending());
            entered.notified().await;
        }
        execute_skydive(&provider, dial(), first())
            .await
            .expect("occupy first");
        if let Some((_, resume)) = barrier {
            resume.notify_one();
        }
        assert!(futures::poll!(&mut waiting).is_pending());
        let acquired = leases
            .requests
            .lock()
            .expect("requests")
            .iter()
            .map(|request| request.account_id().as_str().to_owned())
            .collect::<Vec<_>>();
        if race {
            assert_eq!(acquired, [FIRST, FIRST, SECOND]);
        } else {
            assert_eq!(acquired, [FIRST, SECOND]);
        }
        execute_skydive(&provider, feedback(), first())
            .await
            .expect("free first while queued");
        let (selected, status, _, _) = waiting
            .await
            .expect("reuse first on the next capacity check");
        assert_eq!(selected, FIRST);
        assert_eq!(status, Some(201));
        execute_skydive(
            &provider,
            feedback(),
            attempt_for(client, scope(&[FIRST, SECOND]), AccountAffinity::Strict),
        )
        .await
        .expect("hang up");
    }

    // B、C 均已绑定第一账号。分别在入队前、入队后让其他通话占用该账号且 HTTP 并发已满
    leases.busy_accounts.lock().expect("busy").clear();
    let saturate_first = || {
        leases.signals.lock().expect("signals").insert(
            ProviderAccountId::new(FIRST).expect("first"),
            gateway_core::account::AccountRuntimeSignals {
                in_flight: 2,
                recent_requests: 0,
                last_started_at: None,
                quota_reset_at: None,
                shift_usage: None,
                quota_reset_windows: None,
                quota_remaining_rank: None,
                cooldown: None,
                failure_rate_basis_points: None,
                first_output_latency_ms: None,
            },
        );
    };
    // 仅做过额度预检、尚未建立通话的会话也要避开已被别的会话占用的满载账号
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(5)
        .mount(&server)
        .await;
    let preflight = "key_skydive_preflight";
    let bindings = affinity.binding_count();
    let (bound, _, _, _) = execute_skydive(
        &provider,
        skydive_get_request("skydive-wham-usage", None, &[]),
        queued_skydive_attempt(preflight, scope(&[FIRST, SECOND]), None),
    )
    .await
    .expect("bind first during preflight");
    assert_eq!(bound, FIRST);
    assert_eq!(affinity.binding_count(), bindings + 1);
    for (client, queued) in [(KEY_B, false), (KEY_C, true), (preflight, false)] {
        let attempt = || queued_skydive_attempt(client, scope(&[FIRST, SECOND]), None);
        let mut waiting = Box::pin(execute_skydive(&provider, dial(), attempt()));
        // 另一通话已进入租约准入，队位建立后才登记通话占用
        let mut owner = Box::pin(execute_skydive(&provider, dial(), first()));
        if queued {
            let (entered, resume) = leases.before_scheduling_acquire.arm();
            assert!(futures::poll!(&mut owner).is_pending());
            entered.notified().await;
            saturate_first();
            leases.requests.lock().expect("requests").clear();
            assert!(futures::poll!(&mut waiting).is_pending());
            assert!(leases.requests.lock().expect("requests").is_empty());
            resume.notify_one();
        }
        owner.await.expect("occupy first");
        saturate_first();
        let (selected, _, _, _) = waiting.await.expect("skip occupied strict queue target");
        assert_eq!(selected, SECOND);
        leases.signals.lock().expect("signals").clear();
        execute_skydive(&provider, feedback(), first())
            .await
            .expect("release first");
        execute_skydive(&provider, feedback(), attempt())
            .await
            .expect("release second");
    }

    // S 的严格亲和指向 A，但 S 可改写为 T1 或 T2。不能为 T2 排队等待 A
    let sessions = [
        b"0195f3c0-0000-7000-8000-000000000aa1",
        b"0195f3c0-0000-7000-8000-000000000aa2",
    ];
    let ingress = [(
        "session-id",
        b"0195f3c0-0000-7000-8000-000000000aa0" as &[u8],
    )];
    let offer = || {
        skydive_request(
            "skydive-realtime-sd",
            None,
            &ingress,
            Bytes::from_static(b"v=0\r\n"),
        )
    };
    let hangup = || {
        skydive_request(
            "skydive-feedback-complete",
            None,
            &ingress,
            Bytes::from_static(b"{}"),
        )
    };
    let attempt = |i: usize| {
        queued_skydive_attempt(
            KEY_A,
            scope(&[FIRST, SECOND]),
            Some(Arc::new(AttemptSessionRewriter {
                session_id: sessions[i],
            })),
        )
    };
    // 新入口先在 B 试探，再按改写后的 T1 到 A 重协商。随后 B 满载也不能阻止挂断
    let second_ingress = [(
        "session-id",
        b"0195f3c0-0000-7000-8000-000000000aa3" as &[u8],
    )];
    for (early, failures) in [(true, 0), (false, 1), (false, 6)] {
        let mut opening = Arc::clone(&provider)
            .execute(offer(), attempt(0))
            .await
            .expect("reserve via S1");
        let owner = opening.metadata().provider_account_id().clone();
        assert_eq!(owner.as_str(), FIRST);
        // 占用已经晋升，主归属尚未发布。暂停首拨直到新入口的协商完成
        tokio::time::resume();
        let (active, publish) = affinity.after_resource_replace.arm();
        let initial = tokio::spawn(async move {
            while let Some(event) = opening.next().await {
                event.expect("finish open via S1");
            }
        });
        active.notified().await;
        let opening = if early {
            Some(initial)
        } else {
            publish.notify_one();
            initial.await.expect("publish S1 first");
            None
        };
        let owner = owner.as_str();
        let mut renewal = Arc::clone(&provider)
            .execute(
                skydive_request(
                    "skydive-realtime-sd",
                    None,
                    &second_ingress,
                    Bytes::from_static(b"v=0\r\n"),
                ),
                attempt(0),
            )
            .await
            .expect("reserve renegotiation via S2");
        assert_eq!(renewal.metadata().provider_account_id().as_str(), owner);
        // 挂断已登记但结果仍未知，重协商成功只续接原通话的入口，不能撤销挂断
        let mut failed = Arc::clone(&provider)
            .execute(
                skydive_request(
                    "skydive-feedback-complete",
                    None,
                    &ingress,
                    Bytes::from_static(br#"{"fail":true}"#),
                ),
                attempt(0),
            )
            .await
            .expect("register feedback before the renewal succeeds");
        // 已有主归属和 S1 时，只让新增 S2 的别名写入失败，覆盖重试和临时索引
        affinity
            .fail_resource_creates
            .store(failures, std::sync::atomic::Ordering::Relaxed);
        while let Some(event) = renewal.next().await {
            event.expect("complete renewal during feedback");
        }
        if let Some(initial) = opening {
            assert!(!initial.is_finished());
            publish.notify_one();
            initial.await.expect("finish initial publication");
        }
        assert_eq!(
            affinity
                .fail_resource_creates
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        tokio::time::pause();
        let mut status = None;
        while let Some(event) = failed.next().await {
            if let Err(error) = event {
                status = error.upstream_status();
            }
        }
        assert_eq!(status, Some(503));
        leases
            .busy_accounts
            .lock()
            .expect("busy")
            .insert(ProviderAccountId::new(SECOND).expect("B"));
        let (usage, _, _, _) = execute_skydive(
            &provider,
            skydive_get_request("skydive-wham-usage", None, &second_ingress),
            attempt(0),
        )
        .await
        .expect("query usage via S2 without waiting for B");
        assert_eq!(usage, owner);
        let (released, _, _, _) = execute_skydive(
            &provider,
            skydive_request(
                "skydive-feedback-complete",
                None,
                &second_ingress,
                Bytes::from_static(b"{}"),
            ),
            attempt(0),
        )
        .await
        .expect("hang up via S2 without waiting for B");
        assert_eq!(released, owner);
        assert_eq!(affinity.skydive_active_resource_count(), 0);
        leases.busy_accounts.lock().expect("busy").clear();
    }

    let (a, _, _, _) = execute_skydive(&provider, offer(), attempt(0))
        .await
        .expect("connect T1");
    assert_eq!(a, FIRST);
    leases
        .busy_accounts
        .lock()
        .expect("busy")
        .insert(ProviderAccountId::new(a.clone()).expect("A"));
    // 入口尚且只有 T1 的别名。确认仍是 T1 时应等 A，改写为 T2 时则直接使用空闲的 B
    let mut same = Box::pin(execute_skydive(&provider, offer(), attempt(0)));
    assert!(futures::poll!(&mut same).is_pending());
    leases.busy_accounts.lock().expect("busy").clear();
    assert_eq!(same.await.expect("wait for T1").0, a);
    saturate_first();
    // T2 尚未建连，三种配套请求不能被入口仅有的 T1 别名挡住
    Mock::given(method("GET"))
        .and(path("/backend-api/tbo/primary"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;
    let statsig = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/initialize"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&statsig)
        .await;
    for request in [
        skydive_get_request("skydive-tbo-primary", None, &ingress),
        skydive_get_request("skydive-wham-usage", None, &ingress),
        skydive_request(
            "skydive-ab-initialize",
            None,
            &ingress,
            Bytes::from_static(b"{}"),
        ),
    ] {
        let probe = queued_skydive_attempt(
            KEY_A,
            scope(&[FIRST, SECOND]),
            Some(Arc::new(StatsigLoopback {
                uri: statsig.uri(),
                rewrite: Some(sessions[1]),
            })),
        );
        let (account, _, _, _) = execute_skydive(&provider, request, probe)
            .await
            .expect("preflight T2 without waiting for T1");
        assert_eq!(account, SECOND);
    }
    let (b, _, _, _) = execute_skydive(&provider, offer(), attempt(1))
        .await
        .expect("connect T2 while the only alias points to busy T1");
    assert_ne!(a, b);
    let (renewed, _, _, _) = execute_skydive(&provider, offer(), attempt(1))
        .await
        .expect("renegotiate T2 while A is full");
    assert_eq!(renewed, b);
    let (released, _, _, _) = execute_skydive(&provider, hangup(), attempt(1))
        .await
        .expect("hang up T2 while A is full");
    assert_eq!(released, b);
    let mut closing = Box::pin(execute_skydive(&provider, hangup(), attempt(0)));
    assert!(futures::poll!(&mut closing).is_pending());
    leases.signals.lock().expect("signals").clear();
    let (released, _, _, _) = closing.await.expect("hang up T1");
    assert_eq!(released, a);
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    let (a, _, _, _) = execute_skydive(&provider, offer(), attempt(0))
        .await
        .expect("reopen T1");
    let (b, _, _, _) = execute_skydive(&provider, offer(), attempt(1))
        .await
        .expect("reopen T2");
    assert_ne!(a, b);
    leases
        .busy_accounts
        .lock()
        .expect("busy")
        .insert(ProviderAccountId::new(a.clone()).expect("A"));
    // T2 正在挂断时重拨，T1 此时挂断不能清掉重拨失败后仍需使用的 T2 别名
    let old_feedback = Arc::clone(&provider)
        .execute(hangup(), attempt(1))
        .await
        .expect("prepare T2 feedback");
    let redial = Arc::clone(&provider)
        .execute(offer(), attempt(1))
        .await
        .expect("redial T2 while closing");
    leases.busy_accounts.lock().expect("busy").clear();
    let (released, _, _, _) = execute_skydive(&provider, hangup(), attempt(0))
        .await
        .expect("hang up T1");
    assert_eq!(released, a);
    let (reverted, done) = affinity.after_resource_replace.arm();
    drop(old_feedback);
    reverted.notified().await;
    done.notify_one();
    let (restored, done) = affinity.after_resource_remove.arm();
    drop(redial);
    restored.notified().await;
    done.notify_one();
    leases
        .busy_accounts
        .lock()
        .expect("busy")
        .insert(ProviderAccountId::new(a).expect("A"));
    let (released, _, _, _) = execute_skydive(&provider, hangup(), attempt(1))
        .await
        .expect("hang up restored T2 while A is full");
    assert_eq!(released, b);
    assert_eq!(affinity.skydive_active_resource_count(), 0);
}

async fn assert_closed_before_send(mut stream: ProviderStream) {
    let error = stream
        .next()
        .await
        .expect("first event")
        .expect_err("stale call request");
    assert_eq!(error.kind(), ProviderErrorKind::AccountCapacityUnavailable);
    assert_eq!(
        error.send_state(),
        gateway_core::upstream::UpstreamSendState::NotSent
    );
    assert!(error.retry_is_prohibited());
}

#[derive(Debug, Default)]
struct SkydiveOutboundBarrier {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl MiddlewarePlan for SkydiveOutboundBarrier {
    fn handle(
        &self,
        _: MiddlewareContext,
        request: MiddlewareRequest,
        next: MiddlewareNext,
    ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
        next.run(request)
    }

    fn has_outbound(&self, _: &MiddlewareContext) -> bool {
        true
    }

    fn handle_outbound(
        &self,
        _: MiddlewareContext,
        request: outbound::Request,
        next: outbound::Next,
    ) -> BoxFuture<'static, Result<outbound::Request, MiddlewareError>> {
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
            next.run(request).await
        })
    }
}

#[tokio::test]
async fn skydive_hangup_fences_unsent_sdp_through_attempt_and_outbound() {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("plus")).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let upstream = MockServer::start().await;
    let feedback_path = "/backend-api/conversation/voice/skydive/feedback/complete";
    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path(feedback_path))
        .respond_with(ResponseTemplate::new(204))
        .mount(&upstream)
        .await;
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("{}/backend-api", upstream.uri()),
        Arc::new(TestLeaseCoordinator::default()),
    );
    let scope = scope_for_accounts(
        &[FIRST],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let attempt = |plan| {
        attempt_with_middleware_and_rpm(KEY_A, scope.clone(), AccountAffinity::Preferred, 0, plan)
    };
    let headers = [(
        "session-id",
        b"0195f3c0-0000-7000-8000-0000000000ff" as &[u8],
    )];
    let offer = || {
        skydive_request(
            "skydive-realtime-sd",
            None,
            &headers,
            Bytes::from_static(b"v=0\r\n"),
        )
    };
    let hangup = || {
        skydive_request(
            "skydive-feedback-complete",
            None,
            &headers,
            Bytes::from_static(b"{}"),
        )
    };

    // 无归属的挂断尚未发送，新的通话已在同一账号上预占，不能让旧挂断发给新通话
    let stale = Arc::clone(&provider)
        .execute(hangup(), attempt(None))
        .await
        .expect("prepare feedback before any dial");

    // 已经领到账号，Core 尚未开始消费首拨流
    let cold = Arc::clone(&provider)
        .execute(offer(), attempt(None))
        .await
        .expect("cold offer");
    assert_closed_before_send(stale).await;
    execute_skydive(&provider, hangup(), attempt(None))
        .await
        .expect("hang up before first poll");
    assert_closed_before_send(cold).await;

    // 暂停在 Attempt 的 ICE 重协商必须在准备阶段就失败
    execute_skydive(&provider, offer(), attempt(None))
        .await
        .expect("establish call");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let ice = attempt(Some(Arc::new(AttemptBarrierPassthrough {
        rewrite: None,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    })));
    let waiting = tokio::spawn(Arc::clone(&provider).execute(offer(), ice));
    entered.notified().await;
    execute_skydive(&provider, hangup(), attempt(None))
        .await
        .expect("hang up during Attempt");
    release.notify_one();
    let error = waiting
        .await
        .expect("join ICE")
        .err()
        .expect("reject stale ICE in Attempt");
    assert_eq!(error.kind(), ProviderErrorKind::AccountCapacityUnavailable);
    assert_eq!(
        error.send_state(),
        gateway_core::upstream::UpstreamSendState::NotSent
    );
    assert!(error.retry_is_prohibited());

    // 通过 Attempt 后出站中间件仍可暂停，首拨和重协商均需在真正发送时复核
    for renegotiation in [false, true] {
        if renegotiation {
            execute_skydive(&provider, offer(), attempt(None))
                .await
                .expect("establish again");
        }
        let barrier = Arc::new(SkydiveOutboundBarrier::default());
        let stream = Arc::clone(&provider)
            .execute(offer(), attempt(Some(barrier.clone())))
            .await
            .expect("prepare offer");
        let sending = tokio::spawn(assert_closed_before_send(stream));
        barrier.entered.notified().await;
        execute_skydive(&provider, hangup(), attempt(None))
            .await
            .expect("hang up during Outbound");
        barrier.release.notify_one();
        sending.await.expect("join outbound");
        assert_eq!(affinity.skydive_active_resource_count(), 0);
    }

    // 发包前无法确认占用、主归属或挂断记录时，必须保留未发送语义并撤销首拨
    for failed_read in [1, 2, 3] {
        let mut cold = Arc::clone(&provider)
            .execute(offer(), attempt(None))
            .await
            .expect("reserve");
        affinity
            .fail_resource_read_at
            .store(failed_read, std::sync::atomic::Ordering::Relaxed);
        let error = cold
            .next()
            .await
            .expect("first event")
            .expect_err("unverified offer");
        assert_eq!(
            error.kind(),
            ProviderErrorKind::ProviderInfrastructureUnavailable
        );
        assert_eq!(
            error.send_state(),
            gateway_core::upstream::UpstreamSendState::NotSent
        );
        assert!(error.retry_is_prohibited());
        assert_eq!(affinity.skydive_active_resource_count(), 0);
    }

    let requests = upstream
        .received_requests()
        .await
        .expect("observed upstream requests");
    let paths: Vec<_> = requests.iter().map(|request| request.url.path()).collect();
    assert_eq!(
        paths,
        [
            feedback_path,
            "/realtime/sd",
            feedback_path,
            feedback_path,
            "/realtime/sd",
            feedback_path
        ]
    );
}

#[tokio::test]
async fn skydive_pending_write_cancellation_preserves_only_the_current_call() {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("plus")).await;
    seed_oauth_with_plan(&store, SECOND, Some("plus")).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let leases = Arc::new(TestLeaseCoordinator::default());
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(|request: &wiremock::Request| {
            if request.body.ends_with(b"fail\r\n") {
                ResponseTemplate::new(500)
            } else {
                ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp")
            }
        })
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(|request: &wiremock::Request| {
            ResponseTemplate::new(if request.body == br#"{"fail":true}"# {
                503
            } else {
                204
            })
        })
        .mount(&upstream)
        .await;
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("{}/backend-api", upstream.uri()),
        Arc::clone(&leases),
    );
    let attempt = |accounts: &[&str]| {
        attempt_for(
            KEY_A,
            scope_for_accounts(
                accounts,
                GroupPermissions::default(),
                AccountModelAccess::all(),
            ),
            AccountAffinity::Preferred,
        )
    };
    let headers = [(
        "session-id",
        b"0195f3c0-0000-7000-8000-0000000000fe" as &[u8],
    )];
    let offer = |fail| {
        skydive_request(
            "skydive-realtime-sd",
            None,
            &headers,
            Bytes::from_static(if fail {
                b"v=0\r\na=fail\r\n"
            } else {
                b"v=0\r\n"
            }),
        )
    };
    let hangup = |fail| {
        skydive_request(
            "skydive-feedback-complete",
            None,
            &headers,
            Bytes::from_static(if fail { br#"{"fail":true}"# } else { b"{}" }),
        )
    };

    // 发包前读取占用、主归属和挂断记录，随后只在 201 后首次读预占或更新占用时失败一次
    for read in [true, false] {
        execute_skydive(&provider, offer(false), attempt(&[FIRST]))
            .await
            .expect("bind primary");
        execute_skydive(&provider, hangup(false), attempt(&[FIRST]))
            .await
            .expect("release primary");
        leases
            .busy_accounts
            .lock()
            .expect("busy")
            .insert(ProviderAccountId::new(FIRST).expect("A"));
        let mut stream = Arc::clone(&provider)
            .execute(offer(false), attempt(&[FIRST, SECOND]))
            .await
            .expect("reserve B");
        assert_eq!(stream.metadata().provider_account_id().as_str(), SECOND);
        if read {
            affinity
                .fail_resource_read_at
                .store(4, std::sync::atomic::Ordering::Relaxed);
        } else {
            affinity
                .fail_resource_replaces
                .store(1, std::sync::atomic::Ordering::Relaxed);
        }
        while let Some(event) = stream.next().await {
            event.expect("recover a transient handoff failure after 201");
        }
        leases.busy_accounts.lock().expect("busy").clear();
        // 主亲和仍在 A，已确认的通话归属 B 应同时传给 Attempt 与 Outbound
        let observed = Arc::new(AccountObservations::default());
        for request in [offer(false), hangup(false)] {
            let (account, _, _, _) = execute_skydive(
                &provider,
                request,
                attempt_with_middleware_and_rpm(
                    KEY_A,
                    scope_for_accounts(
                        &[FIRST, SECOND],
                        GroupPermissions::default(),
                        AccountModelAccess::all(),
                    ),
                    AccountAffinity::Preferred,
                    0,
                    Some(observed.clone()),
                ),
            )
            .await
            .expect("follow the established account");
            assert_eq!(account, SECOND);
        }
        observed.assert_relations(&[gateway_core::account::AccountRelation::Same; 2]);
        assert_eq!(affinity.skydive_active_resource_count(), 0);
    }

    // 上游建连成功后，分别丢失活跃占用、首个主归属和换号替换主归属的回执
    for stage in ["active", "create", "replace"] {
        if stage == "replace" {
            execute_skydive(&provider, offer(false), attempt(&[FIRST]))
                .await
                .expect("establish A");
            leases
                .busy_accounts
                .lock()
                .expect("busy")
                .insert(ProviderAccountId::new(FIRST).expect("A"));
        }
        let mut stream = Arc::clone(&provider)
            .execute(offer(false), attempt(&[FIRST, SECOND]))
            .await
            .expect("reserve call");
        let owner = stream.metadata().provider_account_id().clone();
        let (active, resume) = affinity.after_resource_replace.arm();
        let sending = tokio::spawn(async move {
            while let Some(event) = stream.next().await {
                event.expect("read back committed state");
            }
        });
        active.notified().await;
        if stage != "active" {
            let (published, _ack) = if stage == "create" {
                affinity.after_resource_create.arm()
            } else {
                affinity.after_resource_replace.arm()
            };
            resume.notify_one();
            published.notified().await;
        }
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(1)).await;
        sending.await.expect("finish after lost acknowledgement");
        tokio::time::resume();
        leases.busy_accounts.lock().expect("busy").clear();
        let (released, _, _, _) =
            execute_skydive(&provider, hangup(false), attempt(&[FIRST, SECOND]))
                .await
                .expect("hang up actual owner");
        assert_eq!(released, owner.as_str(), "{stage}");
        assert_eq!(affinity.skydive_active_resource_count(), 0, "{stage}");
    }

    // 暂停在存储已写入但请求还未收到回执的时刻，分别丢弃准备任务或触发写超时
    for timeout in [false, true] {
        for redial in [false, true] {
            let failed = if redial {
                execute_skydive(&provider, offer(false), attempt(&[FIRST]))
                    .await
                    .expect("establish");
                Some(
                    Arc::clone(&provider)
                        .execute(hangup(true), attempt(&[FIRST]))
                        .await
                        .expect("mark closing"),
                )
            } else {
                None
            };
            let sent = upstream.received_requests().await.expect("before").len();
            let (selecting, acquire) = leases.before_scheduling_acquire.arm();
            let task = tokio::spawn(Arc::clone(&provider).execute(offer(false), attempt(&[FIRST])));
            selecting.notified().await;
            tokio::time::pause();
            let (written, _ack) = if redial {
                affinity.after_resource_replace.arm()
            } else {
                affinity.after_resource_create.arm()
            };
            acquire.notify_one();
            written.notified().await;
            let (cleaned, done) = if redial {
                affinity.after_resource_replace.arm()
            } else {
                affinity.after_resource_remove.arm()
            };
            if timeout {
                tokio::time::advance(Duration::from_secs(1)).await;
            } else {
                task.abort();
            }
            tokio::time::timeout(Duration::from_secs(2), cleaned.notified())
                .await
                .expect("unacknowledged write rolled back");
            done.notify_one();
            let result = task.await;
            tokio::time::resume();
            if timeout {
                let error = result
                    .expect("join timed-out claim")
                    .err()
                    .expect("claim timeout");
                assert_eq!(
                    error.kind(),
                    ProviderErrorKind::ProviderInfrastructureUnavailable
                );
                assert_eq!(
                    error.send_state(),
                    gateway_core::upstream::UpstreamSendState::NotSent
                );
            } else {
                assert!(result.is_err_and(|error| error.is_cancelled()));
            }
            assert_eq!(
                upstream.received_requests().await.expect("after").len(),
                sent
            );
            if let Some(mut failed) = failed {
                let mut status = None;
                while let Some(event) = failed.next().await {
                    if let Err(error) = event {
                        status = error.upstream_status();
                    }
                }
                assert_eq!(status, Some(503));
                let error = execute_skydive(&provider, offer(true), attempt(&[FIRST]))
                    .await
                    .expect_err("original ICE");
                assert_eq!(error.upstream_status(), Some(500));
                assert!(error.retry_is_prohibited());
                execute_skydive(&provider, hangup(false), attempt(&[FIRST]))
                    .await
                    .expect("original hangup");
            }
            assert_eq!(affinity.skydive_active_resource_count(), 0);
        }
    }

    // 另一账号接管后，旧通话即使仍嵌在预占里也不能在回滚时恢复
    for (newer_on_a, feedback_first) in [(false, false), (false, true), (true, false), (true, true)]
    {
        execute_skydive(&provider, offer(false), attempt(&[FIRST]))
            .await
            .expect("call on A");
        let mut failed = Arc::clone(&provider)
            .execute(hangup(true), attempt(&[FIRST]))
            .await
            .expect("mark A closing");
        let reserve =
            |fail, accounts: &[&str]| Arc::clone(&provider).execute(offer(fail), attempt(accounts));
        let (redial, mut takeover) = if newer_on_a {
            let takeover = reserve(false, &[SECOND]).await.expect("reserve B first");
            (
                reserve(true, &[FIRST]).await.expect("reserve A second"),
                takeover,
            )
        } else {
            let redial = reserve(true, &[FIRST]).await.expect("reserve A first");
            (
                redial,
                reserve(false, &[FIRST, SECOND])
                    .await
                    .expect("reserve B second"),
            )
        };
        assert_eq!(redial.metadata().provider_account_id().as_str(), FIRST);
        assert_eq!(takeover.metadata().provider_account_id().as_str(), SECOND);
        while let Some(event) = takeover.next().await {
            event.expect("B takes over");
        }
        let status = async |stream: &mut ProviderStream| {
            while let Some(event) = stream.next().await {
                if let Err(error) = event {
                    return error.upstream_status();
                }
            }
            None
        };
        if feedback_first {
            assert_eq!(status(&mut failed).await, Some(503));
        }
        if newer_on_a {
            let mut redial = redial;
            assert_eq!(status(&mut redial).await, Some(500));
        } else {
            let before = upstream
                .received_requests()
                .await
                .expect("before redial")
                .len();
            assert_closed_before_send(redial).await;
            assert_eq!(
                upstream
                    .received_requests()
                    .await
                    .expect("after redial")
                    .len(),
                before
            );
        }
        if !feedback_first {
            assert_eq!(status(&mut failed).await, Some(503));
        }
        assert_eq!(
            affinity.skydive_active_resource_count(),
            2,
            "only the new call on B"
        );
        let (released, _, _, _) =
            execute_skydive(&provider, hangup(false), attempt(&[FIRST, SECOND]))
                .await
                .expect("hang up B");
        assert_eq!(released, SECOND);
        assert_eq!(affinity.skydive_active_resource_count(), 0);
    }
}

#[tokio::test]
async fn skydive_pending_isolation_closing_continuity_delayed_conflict_and_generation_fencing() {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("plus")).await;
    seed_oauth_with_plan(&store, SECOND, Some("pro")).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let leases = Arc::new(TestLeaseCoordinator::default());
    leases.enable_rpm_enforcement();

    let reneg_409_idle_entered = Arc::new(tokio::sync::Notify::new());
    let reneg_409_idle_release = Arc::new(tokio::sync::Notify::new());
    let reneg_409_redial_entered = Arc::new(tokio::sync::Notify::new());
    let reneg_409_redial_release = Arc::new(tokio::sync::Notify::new());
    let older_dial_entered = Arc::new(tokio::sync::Notify::new());
    let older_dial_release = Arc::new(tokio::sync::Notify::new());
    let closing_fb_entered = Arc::new(tokio::sync::Notify::new());
    let closing_fb_release = Arc::new(tokio::sync::Notify::new());

    let idle_in = Arc::clone(&reneg_409_idle_entered);
    let idle_out = Arc::clone(&reneg_409_idle_release);
    let redial_in = Arc::clone(&reneg_409_redial_entered);
    let redial_out = Arc::clone(&reneg_409_redial_release);
    let older_in = Arc::clone(&older_dial_entered);
    let older_out = Arc::clone(&older_dial_release);
    let fb_in = Arc::clone(&closing_fb_entered);
    let fb_out = Arc::clone(&closing_fb_release);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind four-state barrier upstream");
    let barrier_addr = listener.local_addr().expect("four-state barrier addr");
    let (destinations, mut received) = tokio::sync::mpsc::unbounded_channel();
    let barrier_server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let idle_in = Arc::clone(&idle_in);
            let idle_out = Arc::clone(&idle_out);
            let redial_in = Arc::clone(&redial_in);
            let redial_out = Arc::clone(&redial_out);
            let older_in = Arc::clone(&older_in);
            let older_out = Arc::clone(&older_out);
            let fb_in = Arc::clone(&fb_in);
            let fb_out = Arc::clone(&fb_out);
            let destinations = destinations.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut raw = Vec::with_capacity(1024);
                let mut chunk = [0_u8; 1024];
                let mut expected_total = None;
                loop {
                    let n = socket.read(&mut chunk).await.expect("read http request");
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none()
                        && let Some(header_end) =
                            raw.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        let body_start = header_end + 4;
                        let head = String::from_utf8_lossy(&raw[..header_end]);
                        let content_len = head
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        expected_total = Some(body_start + content_len);
                    }
                    if expected_total.is_some_and(|total| raw.len() >= total) {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&raw);
                if text.starts_with("POST /realtime/sd ") {
                    if text.contains("a=fail-pending-500") {
                        let body = "{\"detail\":\"transient failure\"}";
                        let resp = format!(
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        socket.write_all(resp.as_bytes()).await.expect("write 500");
                    } else if text.contains("a=delayed-409-idle") {
                        idle_in.notify_one();
                        idle_out.notified().await;
                        let body = "{\"detail\":\"conflict\"}";
                        let resp = format!(
                            "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        socket
                            .write_all(resp.as_bytes())
                            .await
                            .expect("write delayed 409 idle");
                    } else if text.contains("a=delayed-409-redial") {
                        redial_in.notify_one();
                        redial_out.notified().await;
                        let body = "{\"detail\":\"conflict\"}";
                        let resp = format!(
                            "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        socket
                            .write_all(resp.as_bytes())
                            .await
                            .expect("write delayed 409 redial");
                    } else {
                        if text.contains("a=older-initial-dial") {
                            older_in.notify_one();
                            older_out.notified().await;
                        }
                        let body = "v=0\r\na=answer\r\n";
                        let resp = format!(
                            "HTTP/1.1 201 Created\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        socket.write_all(resp.as_bytes()).await.expect("write 201");
                    }
                } else {
                    if text.contains("verify_target") {
                        let account = text
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("chatgpt-account-id"))
                            .expect("upstream account header")
                            .1
                            .trim()
                            .to_owned();
                        destinations.send(account).expect("record feedback target");
                    }
                    if text.contains("\"hold\":\"closing-race\"") {
                        fb_in.notify_one();
                        fb_out.notified().await;
                    }
                    if text.contains("\"fail_503\":true") {
                        let body = "{\"detail\":\"feedback upstream unavailable\"}";
                        let resp = format!(
                            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        socket
                            .write_all(resp.as_bytes())
                            .await
                            .expect("write feedback 503");
                    } else {
                        socket
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .await
                            .expect("write feedback 204");
                    }
                }
            });
        }
    });

    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("http://{barrier_addr}/backend-api"),
        Arc::clone(&leases),
    );
    let single_scope = scope_for_accounts(
        &[FIRST],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let dual_scope = scope_for_accounts(
        &[FIRST, SECOND],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );

    // 1. Pending 与 Active 严格区分：未建连成功的 Pending 预占拒绝同一会话重复拨号共享，不额外消耗 RPM，且首拨失败时完整回滚
    let pending_entered = Arc::new(tokio::sync::Notify::new());
    let pending_release = Arc::new(tokio::sync::Notify::new());
    let pending_barrier: Arc<dyn MiddlewarePlan> = Arc::new(AttemptBarrierPassthrough {
        rewrite: None,
        entered: Arc::clone(&pending_entered),
        release: Arc::clone(&pending_release),
    });
    let provider_for_pending = Arc::clone(&provider);
    let scope_for_pending = single_scope.clone();
    let pending_dial = tokio::spawn(async move {
        execute_skydive(
            &provider_for_pending,
            skydive_request(
                "skydive-realtime-sd",
                None,
                &[("session-id", b"0195f3c0-0000-7000-8000-000000000101")],
                Bytes::from_static(b"v=0\r\na=fail-pending-500\r\n"),
            ),
            attempt_with_middleware_and_rpm(
                KEY_A,
                scope_for_pending,
                AccountAffinity::Strict,
                2,
                Some(pending_barrier),
            ),
        )
        .await
    });
    pending_entered.notified().await;
    let lease_count_during_pending = leases.requests.lock().expect("lease requests").len();

    let duplicate_while_pending = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-000000000101")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            single_scope.clone(),
            AccountAffinity::Strict,
            2,
            None,
        ),
    )
    .await
    .expect_err("second dial while initial reservation is still Pending must not share Pending");
    assert_eq!(
        duplicate_while_pending.kind(),
        ProviderErrorKind::AccountCapacityUnavailable
    );
    assert_eq!(
        duplicate_while_pending.retry_after(),
        Some(Duration::from_secs(15))
    );
    assert_eq!(
        leases.requests.lock().expect("lease requests").len(),
        lease_count_during_pending,
        "pre-lease Pending rejection must not consume an extra scheduling lease or RPM slot"
    );

    pending_release.notify_one();
    let first_failed = pending_dial
        .await
        .expect("join pending dial")
        .expect_err("initial pending dial fails 500");
    assert_eq!(first_failed.upstream_status(), Some(500));
    assert_eq!(
        affinity.skydive_active_resource_count(),
        0,
        "failed Pending reservation must roll back cleanly"
    );
    leases.reset_rpm_window();

    // 2. Closing 连续性：重协商在 pre_lease_check 观测到 Active 后、进入 try_claim_realtime_call 前遭遇 feedback/complete 标记 Closing，
    // 必须沿用原 call_id 且不重建幽灵占用
    let closing_headers = [(
        "session-id",
        b"0195f3c0-0000-7000-8000-000000000102" as &[u8],
    )];
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &closing_headers,
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("establish call before closing race");

    let (acquire_entered, acquire_release) = leases.before_scheduling_acquire.arm();
    let provider_for_closing_reneg = Arc::clone(&provider);
    let scope_for_closing_reneg = single_scope.clone();
    let racing_reneg = tokio::spawn(async move {
        let headers = [(
            "session-id",
            b"0195f3c0-0000-7000-8000-000000000102" as &[u8],
        )];
        execute_skydive(
            &provider_for_closing_reneg,
            skydive_request(
                "skydive-realtime-sd",
                None,
                &headers,
                Bytes::from_static(b"v=0\r\na=reneg-across-closing\r\n"),
            ),
            attempt_for(KEY_A, scope_for_closing_reneg, AccountAffinity::Strict),
        )
        .await
    });
    acquire_entered.notified().await;

    let provider_for_closing_fb = Arc::clone(&provider);
    let scope_for_closing_fb = single_scope.clone();
    let racing_feedback = tokio::spawn(async move {
        execute_skydive(
            &provider_for_closing_fb,
            skydive_request(
                "skydive-feedback-complete",
                None,
                &[
                    ("session-id", b"0195f3c0-0000-7000-8000-000000000102"),
                    ("content-type", b"application/json"),
                ],
                Bytes::from_static(b"{\"hold\":\"closing-race\"}"),
            ),
            attempt_for(KEY_A, scope_for_closing_fb, AccountAffinity::Strict),
        )
        .await
    });
    closing_fb_entered.notified().await;

    acquire_release.notify_one();
    let (_, reneg_status, _, _) = racing_reneg
        .await
        .expect("join racing renegotiation")
        .expect("racing renegotiation returns 201");
    assert_eq!(reneg_status, Some(201));

    closing_fb_release.notify_one();
    let (_, fb_status, _, _) = racing_feedback
        .await
        .expect("join racing feedback")
        .expect("racing feedback returns 204");
    assert_eq!(fb_status, Some(204));
    assert_eq!(
        affinity.skydive_active_resource_count(),
        0,
        "renegotiation across Active->Closing boundary must not mint a ghost call_id"
    );

    let preferred = || attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred);
    let dial = || {
        skydive_request(
            "skydive-realtime-sd",
            None,
            &closing_headers,
            Bytes::from_static(b"v=0\r\n"),
        )
    };
    let feedback = || {
        skydive_request(
            "skydive-feedback-complete",
            None,
            &closing_headers,
            Bytes::from_static(b"{}"),
        )
    };
    // 替换主归属后，旧占用删除连续失败，分别覆盖同步重试和后台补做
    for failures in [6, 12] {
        let (original, _, _, _) = execute_skydive(&provider, dial(), preferred())
            .await
            .expect("establish before migration");
        let original = ProviderAccountId::new(original).expect("A");
        leases
            .busy_accounts
            .lock()
            .expect("busy")
            .insert(original.clone());
        affinity
            .fail_resource_removes
            .store(failures, std::sync::atomic::Ordering::Relaxed);
        let switched = execute_skydive(&provider, dial(), preferred()).await;
        if failures == 12 {
            let failure = switched.expect_err("local cleanup failed twice");
            assert_eq!(
                failure.send_state(),
                gateway_core::upstream::UpstreamSendState::Sent
            );
            assert!(failure.retry_is_prohibited());
        } else {
            assert_ne!(switched.expect("retry local release").0, original.as_str());
        }
        leases.busy_accounts.lock().expect("busy").clear();
        let (released, _, _, _) = execute_skydive(&provider, feedback(), preferred())
            .await
            .expect("hang up successor");
        assert_ne!(released, original.as_str());
        assert_eq!(
            affinity.skydive_active_resource_count(),
            0,
            "failed removals {failures}"
        );
    }

    // A 满载后由 B 接手，在 B 的上游响应、占用更新和主归属更新三个位置暂停
    for pause in ["upstream", "active", "owner"] {
        let (original, _, _, _) = execute_skydive(&provider, dial(), preferred())
            .await
            .expect("initial call");
        let original = ProviderAccountId::new(original).expect("original account");
        leases
            .busy_accounts
            .lock()
            .expect("busy")
            .insert(original.clone());
        let mut switching = Arc::clone(&provider)
            .execute(
                skydive_request(
                    "skydive-realtime-sd",
                    None,
                    &closing_headers,
                    Bytes::from_static(b"v=0\r\na=older-initial-dial\r\n"),
                ),
                preferred(),
            )
            .await
            .expect("switch while A is full");
        let target = switching.metadata().provider_account_id().clone();
        assert_ne!(original, target);
        let response = tokio::spawn(async move {
            while let Some(event) = switching.next().await {
                event.expect("already sent");
            }
        });
        older_dial_entered.notified().await;
        let mut resume = Arc::clone(&older_dial_release);
        if pause != "upstream" {
            let (active, acknowledge) = affinity.after_resource_replace.arm();
            resume.notify_one();
            active.notified().await;
            resume = acknowledge;
        }
        if pause == "owner" {
            let (published, acknowledge) = affinity.after_resource_replace.arm();
            resume.notify_one();
            published.notified().await;
            resume = acknowledge;
        }
        leases.busy_accounts.lock().expect("busy").remove(&original);
        let (released, status, _, _) = execute_skydive(&provider, feedback(), preferred())
            .await
            .expect("close while B takes over");
        assert_eq!(released, target.as_str());
        assert_eq!(status, Some(204));
        resume.notify_one();
        response.await.expect("finish delayed 201");
        assert_eq!(
            affinity.skydive_active_resource_count(),
            0,
            "residual call at {pause}"
        );
        let original_only = scope_for_accounts(
            &[original.as_str()],
            GroupPermissions::default(),
            AccountModelAccess::all(),
        );
        execute_skydive(
            &provider,
            dial(),
            attempt_for(KEY_A, original_only, AccountAffinity::Preferred),
        )
        .await
        .expect("redial immediately on A");
        execute_skydive(&provider, feedback(), preferred())
            .await
            .expect("release redial");
        assert_eq!(affinity.skydive_active_resource_count(), 0);
    }

    // 旧重协商在租约前已看到 Active，恢复时同账号已被新的重拨预占
    let (owner, _, _, _) = execute_skydive(&provider, dial(), preferred())
        .await
        .expect("establish preferred call");
    let (entered, release) = leases.before_scheduling_acquire.arm();
    let old_provider = Arc::clone(&provider);
    let old_dial = dial();
    let old_attempt = preferred();
    let old_reneg =
        tokio::spawn(async move { execute_skydive(&old_provider, old_dial, old_attempt).await });
    entered.notified().await;

    // 暂不消费两个响应流，将反馈与重拨分别停在 Closing 和 Pending
    let mut closing = Arc::clone(&provider)
        .execute(feedback(), preferred())
        .await
        .expect("begin feedback");
    let mut redial = Arc::clone(&provider)
        .execute(dial(), preferred())
        .await
        .expect("reserve new dial");
    assert_eq!(redial.metadata().provider_account_id().as_str(), owner);
    release.notify_one();
    let (reneg_owner, status, _, _) = old_reneg.await.expect("join old ICE").expect("old ICE");
    assert_eq!(status, Some(201));
    assert_eq!(
        reneg_owner, owner,
        "old ICE must not become a new dial on the idle account"
    );
    while let Some(event) = closing.next().await {
        event.expect("finish old feedback");
    }
    while let Some(event) = redial.next().await {
        event.expect("finish new dial");
    }
    let (released, _, _, _) = execute_skydive(&provider, feedback(), preferred())
        .await
        .expect("hang up new call");
    assert_eq!(released, owner);
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 挂断既要拦住等待租约的首拨，也要拦住已领序号但尚未读取旧归属的协商
    for rewrite in [
        None,
        Some(b"0195f3c0-0000-7000-8000-0000000001a9".as_slice()),
    ] {
        let attempt = || {
            attempt_with_middleware_and_rpm(
                KEY_A,
                dual_scope.clone(),
                AccountAffinity::Preferred,
                0,
                rewrite.map(|session_id| {
                    Arc::new(AttemptSessionRewriter { session_id }) as Arc<dyn MiddlewarePlan>
                }),
            )
        };
        for (active, redial) in [(false, false), (true, false), (true, true)] {
            let (waiting, resume) = if active {
                execute_skydive(&provider, dial(), attempt())
                    .await
                    .expect("live call");
                affinity.after_resource_replace.arm()
            } else {
                leases.before_scheduling_acquire.arm()
            };
            let p = Arc::clone(&provider);
            let offer = dial();
            let first = attempt();
            let dialing = tokio::spawn(async move { execute_skydive(&p, offer, first).await });
            waiting.notified().await;
            let (_, status, _, _) = execute_skydive(&provider, feedback(), attempt())
                .await
                .expect("close before reservation");
            assert_eq!(status, Some(204));
            if redial {
                execute_skydive(&provider, dial(), attempt())
                    .await
                    .expect("redial before old offer resumes");
            }
            resume.notify_one();
            let error = dialing
                .await
                .expect("join offer")
                .expect_err("pre-lease offer must not survive feedback");
            assert_eq!(
                error.send_state(),
                gateway_core::upstream::UpstreamSendState::NotSent
            );
            assert!(error.retry_is_prohibited());
            if !redial {
                assert_eq!(affinity.skydive_active_resource_count(), 0);
                execute_skydive(&provider, dial(), attempt())
                    .await
                    .expect("later offer can connect");
            }
            assert!(affinity.skydive_active_resource_count() >= 2);
            execute_skydive(&provider, feedback(), attempt())
                .await
                .expect("release later offer");
            assert_eq!(affinity.skydive_active_resource_count(), 0);
        }
    }

    // 挂断已捕获旧通话或尚无归属。更早入场的协商在挂断发包前才确认预占或完成建连
    for (captured, switch, pending) in [
        (false, false, false),
        (false, true, false),
        (false, true, true),
        (true, true, false),
        (true, true, true),
    ] {
        let feedback = || {
            skydive_request(
                "skydive-feedback-complete",
                None,
                &closing_headers,
                Bytes::from_static(br#"{"verify_target":true}"#),
            )
        };
        let (waiting, resume) = if captured {
            execute_skydive(&provider, dial(), preferred())
                .await
                .expect("establish A");
            affinity.after_resource_replace.arm()
        } else {
            leases.before_scheduling_acquire.arm()
        };
        let p = Arc::clone(&provider);
        let offer = dial();
        let attempt = preferred();
        let dialing = tokio::spawn(async move { p.execute(offer, attempt).await });
        waiting.notified().await;
        let mut ending = Arc::clone(&provider)
            .execute(feedback(), preferred())
            .await
            .expect("prepare feedback before the earlier offer resumes");
        let account = ending.metadata().provider_account_id().clone();
        if switch {
            leases
                .busy_accounts
                .lock()
                .expect("busy accounts")
                .insert(account.clone());
        }
        resume.notify_one();
        let mut offer = dialing
            .await
            .expect("join offer")
            .expect("reserve before 204");
        let live = offer.metadata().provider_account_id().clone();
        if !pending {
            while let Some(event) = offer.next().await {
                event.expect("finish dial before hangup");
            }
        }
        leases
            .busy_accounts
            .lock()
            .expect("busy accounts")
            .remove(&account);
        assert_eq!(live != account, switch);
        if switch {
            // 已准备的反馈不能改用另一账号的凭据，更不能在发往错误账号后删除真实通话
            assert_closed_before_send(ending).await;
            assert!(received.try_recv().is_err());
            assert!(affinity.skydive_active_resource_count() > 0);
            let (target, status, _, _) = execute_skydive(&provider, feedback(), preferred())
                .await
                .expect("a fresh hangup targets the earlier offer");
            assert_eq!(target, live.as_str());
            assert_eq!(status, Some(204));
        } else {
            while let Some(event) = ending.next().await {
                event.expect("finish feedback on the same account");
            }
        }
        assert_eq!(
            received.try_recv().expect("one feedback"),
            format!("chatgpt-{}", live.as_str())
        );
        assert!(received.try_recv().is_err());
        assert_eq!(
            affinity.skydive_active_resource_count(),
            0,
            "hangup should release the earlier offer"
        );
        if pending {
            assert_closed_before_send(offer).await;
            assert_eq!(affinity.skydive_active_resource_count(), 0);
        }
    }

    // 首拨已入场但还没有预占。挂断发到 A 后，较早的首拨不得在 B 开始另一场通话
    let (waiting, resume) = leases.before_scheduling_acquire.arm();
    let p = Arc::clone(&provider);
    let offer = dial();
    let attempt = preferred();
    let dialing = tokio::spawn(async move { execute_skydive(&p, offer, attempt).await });
    waiting.notified().await;
    let p = Arc::clone(&provider);
    let hold = skydive_request(
        "skydive-feedback-complete",
        None,
        &closing_headers,
        Bytes::from_static(br#"{"hold":"closing-race"}"#),
    );
    let attempt = preferred();
    let ending = tokio::spawn(async move { execute_skydive(&p, hold, attempt).await });
    closing_fb_entered.notified().await;
    leases
        .busy_accounts
        .lock()
        .expect("busy")
        .insert(ProviderAccountId::new(FIRST).expect("A"));
    resume.notify_one();
    let result = dialing.await.expect("join earlier offer");
    closing_fb_release.notify_one();
    let (sent, status, _, _) = ending
        .await
        .expect("join hanging feedback")
        .expect("finish feedback");
    leases.busy_accounts.lock().expect("busy").clear();
    assert_eq!(sent, FIRST);
    assert_eq!(status, Some(204));
    let error = result.expect_err("do not start B during earlier pending hangup");
    assert_eq!(
        error.send_state(),
        gateway_core::upstream::UpstreamSendState::NotSent
    );
    assert!(error.retry_is_prohibited());
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 先让首拨取得序号，再让未看到预占的挂断等租约，首拨在此期间建连
    let (dial_wait, dial_resume) = leases.before_scheduling_acquire.arm();
    let p = Arc::clone(&provider);
    let offer = dial();
    let attempt = preferred();
    let dialing = tokio::spawn(async move { execute_skydive(&p, offer, attempt).await });
    dial_wait.notified().await;
    let (feedback_wait, feedback_resume) = leases.before_scheduling_acquire.arm();
    let p = Arc::clone(&provider);
    let hangup = feedback();
    let attempt = preferred();
    let ending = tokio::spawn(async move { execute_skydive(&p, hangup, attempt).await });
    feedback_wait.notified().await;
    dial_resume.notify_one();
    let (live, _, _, _) = dialing
        .await
        .expect("join first offer")
        .expect("establish during lease wait");
    feedback_resume.notify_one();
    let (released, status, _, _) = ending
        .await
        .expect("join waiting hangup")
        .expect("finish hangup");
    assert_eq!(status, Some(204));
    assert_eq!(released, live);
    assert_eq!(
        affinity.skydive_active_resource_count(),
        0,
        "lease wait cannot hide an earlier dial"
    );

    // 反向时序下，反馈入场后才发起的首拨不属于这次挂断
    let (feedback_wait, feedback_resume) = leases.before_scheduling_acquire.arm();
    let p = Arc::clone(&provider);
    let hangup = feedback();
    let attempt = preferred();
    let ending = tokio::spawn(async move { execute_skydive(&p, hangup, attempt).await });
    feedback_wait.notified().await;
    execute_skydive(&provider, dial(), preferred())
        .await
        .expect("dial after feedback");
    feedback_resume.notify_one();
    let stale = ending
        .await
        .expect("join earlier feedback")
        .expect_err("a hangup without a captured owner must not reach a later call");
    assert_eq!(stale.kind(), ProviderErrorKind::AccountCapacityUnavailable);
    assert_eq!(
        stale.send_state(),
        gateway_core::upstream::UpstreamSendState::NotSent
    );
    assert!(stale.retry_is_prohibited());
    assert_eq!(
        affinity.skydive_active_resource_count(),
        2,
        "earlier feedback must not release a later call"
    );
    execute_skydive(&provider, feedback(), preferred())
        .await
        .expect("release later call");
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 反馈捕获旧通话后暂停在租约前或 Attempt，后发的同账号协商应获得独立通话身份
    for at_attempt in [false, true] {
        let same = || attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Preferred);
        execute_skydive(&provider, dial(), same())
            .await
            .expect("open before feedback");
        let (entered, resume, context) = if at_attempt {
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let context = attempt_with_middleware_and_rpm(
                KEY_A,
                single_scope.clone(),
                AccountAffinity::Preferred,
                0,
                Some(Arc::new(AttemptBarrierPassthrough {
                    rewrite: None,
                    entered: Arc::clone(&entered),
                    release: Arc::clone(&release),
                })),
            );
            (entered, release, context)
        } else {
            let (entered, resume) = leases.before_scheduling_acquire.arm();
            (entered, resume, same())
        };
        let p = Arc::clone(&provider);
        let request = feedback();
        let pending = tokio::spawn(async move { execute_skydive(&p, request, context).await });
        entered.notified().await;
        execute_skydive(&provider, dial(), same())
            .await
            .expect("redial while feedback waits");
        resume.notify_one();
        pending
            .await
            .expect("join old feedback")
            .expect("close original");
        assert_eq!(
            affinity.skydive_active_resource_count(),
            2,
            "keep redial at_attempt={at_attempt}"
        );
        execute_skydive(&provider, feedback(), same())
            .await
            .expect("close new call");
        assert_eq!(affinity.skydive_active_resource_count(), 0);
    }

    // 旧 ICE 等待调度期间原通话已挂断且原账号满载，不得在备用账号重开
    let (live, _, _, _) = execute_skydive(&provider, dial(), preferred())
        .await
        .expect("live before wait");
    let active = ProviderAccountId::new(live).expect("owner");
    let (waiting, resume) = leases.before_scheduling_acquire.arm();
    let p = Arc::clone(&provider);
    let offer = dial();
    let attempt = preferred();
    let old_ice = tokio::spawn(async move { execute_skydive(&p, offer, attempt).await });
    waiting.notified().await;
    execute_skydive(&provider, feedback(), preferred())
        .await
        .expect("close during wait");
    leases
        .busy_accounts
        .lock()
        .expect("busy accounts")
        .insert(active.clone());
    resume.notify_one();
    let expired = old_ice
        .await
        .expect("join ICE")
        .expect_err("closed call cannot escape");
    assert!(expired.retry_is_prohibited());
    leases
        .busy_accounts
        .lock()
        .expect("busy accounts")
        .remove(&active);
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 上游已返回成功，正式归属写入前取消消费，后台应完成交接并清除临时索引
    let mut stream = Arc::clone(&provider)
        .execute(dial(), preferred())
        .await
        .expect("reserve");
    let actual = stream.metadata().provider_account_id().clone();
    let (installing, complete) = affinity.before_resource_create.arm();
    let (cleaned, finish) = affinity.after_resource_remove.arm();
    let task = tokio::spawn(async move {
        while let Some(event) = stream.next().await {
            event.expect("dial");
        }
    });
    installing.notified().await;
    task.abort();
    assert!(task.await.expect_err("cancelled consumer").is_cancelled());
    complete.notify_one();
    cleaned.notified().await;
    finish.notify_one();
    let (closed, _, _, _) = execute_skydive(&provider, feedback(), preferred())
        .await
        .expect("release after cancellation");
    assert_eq!(closed, actual.as_str());
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 归属写失败发生在上游 201 之后，不能交付正常建连结果或重放
    let mut failed = Arc::clone(&provider)
        .execute(dial(), preferred())
        .await
        .expect("before store error");
    affinity
        .fail_resource_creates
        .store(1, std::sync::atomic::Ordering::Relaxed);
    let mut failure = None;
    while let Some(event) = failed.next().await {
        if let Err(error) = event {
            failure = Some(error);
        }
    }
    let error = failure.expect("owner store error");
    assert_eq!(
        error.kind(),
        ProviderErrorKind::ProviderInfrastructureUnavailable
    );
    assert_eq!(
        error.send_state(),
        gateway_core::upstream::UpstreamSendState::Sent
    );
    assert!(error.retry_is_prohibited());
    execute_skydive(&provider, feedback(), preferred())
        .await
        .expect("feedback through retained index");
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 未消费的反馈流没有发包，丢弃后恢复同一通话
    execute_skydive(&provider, dial(), preferred())
        .await
        .expect("open before dropped feedback");
    let unpolled = Arc::clone(&provider)
        .execute(feedback(), preferred())
        .await
        .expect("prepare only");
    let (reverted, done) = affinity.after_resource_replace.arm();
    drop(unpolled);
    reverted.notified().await;
    done.notify_one();
    execute_skydive(&provider, feedback(), preferred())
        .await
        .expect("release restored call");
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 首拨占满原账号时，反馈必须等待原账号或报容量不足，不能把挂断交给另一空闲账号
    for target in [None, Some(b"0195f3c0-0000-7000-8000-0000000000f8" as &[u8])] {
        let attempt = || {
            attempt_with_middleware_and_rpm(
                KEY_A,
                dual_scope.clone(),
                AccountAffinity::Preferred,
                0,
                target.map(|session_id| {
                    Arc::new(AttemptSessionRewriter { session_id }) as Arc<dyn MiddlewarePlan>
                }),
            )
        };
        let dialing = Arc::clone(&provider)
            .execute(dial(), attempt())
            .await
            .expect("reserve dial before account reaches its limit");
        let dialing_id = dialing.metadata().provider_account_id().clone();
        leases
            .busy_accounts
            .lock()
            .expect("busy accounts")
            .insert(dialing_id.clone());
        let blocked = execute_skydive(&provider, feedback(), attempt())
            .await
            .expect_err("pending feedback must not escape to the idle account");
        assert_eq!(
            blocked.kind(),
            ProviderErrorKind::AccountCapacityUnavailable
        );
        leases
            .busy_accounts
            .lock()
            .expect("busy accounts")
            .remove(&dialing_id);
        let (released, _, _, _) = execute_skydive(&provider, feedback(), attempt())
            .await
            .expect("retry pending feedback on the original account");
        assert_eq!(released, dialing_id.as_str());
        assert_closed_before_send(dialing).await;
        assert_eq!(affinity.skydive_active_resource_count(), 0);

        // 挂断已读取入场序号，后发的 B 预占不能改变原目标，B 已取代 A 时也不能接收旧挂断
        for (busy, established) in [(true, false), (false, false), (false, true)] {
            let (account, _, _, _) = execute_skydive(&provider, dial(), attempt())
                .await
                .expect("open A");
            let original = ProviderAccountId::new(account).expect("A");
            let (read, resume) = affinity.after_resource_read.arm();
            let p = Arc::clone(&provider);
            let context = attempt();
            let request = if target.is_some() && !busy {
                // 从另一入口改写到同一生效会话，要求 Attempt 后的归属解析应用同一上限
                skydive_request(
                    "skydive-feedback-complete",
                    None,
                    &[],
                    Bytes::from_static(b"{}"),
                )
            } else {
                feedback()
            };
            let pending = tokio::spawn(async move { execute_skydive(&p, request, context).await });
            read.notified().await;
            leases
                .busy_accounts
                .lock()
                .expect("busy")
                .insert(original.clone());
            let mut later = Arc::clone(&provider)
                .execute(dial(), attempt())
                .await
                .expect("reserve B");
            let next = later.metadata().provider_account_id().clone();
            assert_ne!(original, next);
            if established {
                while let Some(event) = later.next().await {
                    event.expect("B takes over the session");
                }
                resume.notify_one();
                let error = pending
                    .await
                    .expect("join earlier hangup")
                    .expect_err("do not deliver the old hangup to B");
                assert_eq!(
                    error.send_state(),
                    gateway_core::upstream::UpstreamSendState::NotSent
                );
                assert!(error.retry_is_prohibited());
                leases.busy_accounts.lock().expect("busy").clear();
                assert_eq!(
                    execute_skydive(&provider, feedback(), attempt())
                        .await
                        .expect("hang up B with a fresh request")
                        .0,
                    next.as_str()
                );
                assert_eq!(affinity.skydive_active_resource_count(), 0);
                continue;
            }
            {
                let mut unavailable = leases.busy_accounts.lock().expect("busy");
                unavailable.remove(&original);
                if busy {
                    unavailable.insert(next.clone());
                }
            }
            resume.notify_one();
            let (released, status, _, _) = pending
                .await
                .expect("join earlier hangup")
                .expect("hang up A");
            assert_eq!(released, original.as_str());
            assert_eq!(status, Some(204));
            leases.busy_accounts.lock().expect("busy").remove(&next);
            while let Some(event) = later.next().await {
                event.expect("B can still connect");
            }
            let (released, _, _, _) = execute_skydive(&provider, feedback(), attempt())
                .await
                .expect("hang up B");
            assert_eq!(released, next.as_str());
            assert_eq!(affinity.skydive_active_resource_count(), 0);
        }
    }

    // 首拨已入场但仍在 Pending，成功挂断无论先后都应清理该通话且阻止晚到的首拨回写
    for feedback_first in [false, true] {
        let mut initial = Arc::clone(&provider)
            .execute(dial(), preferred())
            .await
            .expect("reserve initial dial");
        let mut hangup = Arc::clone(&provider)
            .execute(feedback(), preferred())
            .await
            .expect("capture pending call for feedback");
        assert_eq!(
            initial.metadata().provider_account_id(),
            hangup.metadata().provider_account_id()
        );
        if !feedback_first {
            while let Some(event) = initial.next().await {
                event.expect("finish dial");
            }
        }
        while let Some(event) = hangup.next().await {
            event.expect("finish hangup");
        }
        if feedback_first {
            assert_closed_before_send(initial).await;
        }
        assert_eq!(
            affinity.skydive_active_resource_count(),
            0,
            "feedback_first={feedback_first}"
        );
    }

    // 反馈在首拨完成前入场，旧反馈返回时同会话已完成重拨
    let mut initial = Arc::clone(&provider)
        .execute(dial(), preferred())
        .await
        .expect("reserve dial before delayed feedback");
    let mut hangup = Arc::clone(&provider)
        .execute(feedback(), preferred())
        .await
        .expect("start hangup while dial is pending");
    while let Some(event) = initial.next().await {
        event.expect("finish first dial before old hangup");
    }
    let (new_owner, _, _, _) = execute_skydive(&provider, dial(), preferred())
        .await
        .expect("redial before old hangup returns");
    assert_eq!(new_owner, hangup.metadata().provider_account_id().as_str());
    while let Some(event) = hangup.next().await {
        event.expect("finish old hangup after successful redial");
    }
    assert_eq!(
        affinity.skydive_active_resource_count(),
        2,
        "redial must survive the old hangup"
    );
    execute_skydive(&provider, feedback(), preferred())
        .await
        .expect("release the redial");
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 同一通话的两次挂断中只有一次失败，仍在途的另一次必须继续隔离重拨
    for pending in [false, true] {
        for cancel in [false, true] {
            let mut initial = Arc::clone(&provider)
                .execute(dial(), preferred())
                .await
                .expect("initial dial");
            if !pending {
                while let Some(event) = initial.next().await {
                    event.expect("establish before overlapping feedback");
                }
            }
            let first = preferred();
            let cancellation = first.cancellation().clone();
            let mut failed = Arc::clone(&provider)
                .execute(
                    skydive_request(
                        "skydive-feedback-complete",
                        None,
                        &closing_headers,
                        Bytes::from_static(br#"{"fail_503":true}"#),
                    ),
                    first,
                )
                .await
                .expect("first feedback");
            let mut late = Arc::clone(&provider)
                .execute(feedback(), preferred())
                .await
                .expect("second feedback");
            if pending {
                while let Some(event) = initial.next().await {
                    event.expect("preserve both feedback markers through 201");
                }
            }
            if cancel {
                cancellation.cancel();
            }
            let mut failure = None;
            while let Some(event) = failed.next().await {
                if let Err(error) = event {
                    failure = Some(error);
                }
            }
            let error = failure.expect("first feedback fails");
            if !cancel {
                assert_eq!(error.upstream_status(), Some(503));
            }
            let (fresh, _, _, _) = execute_skydive(&provider, dial(), preferred())
                .await
                .expect("redial");
            assert_eq!(fresh, late.metadata().provider_account_id().as_str());
            while let Some(event) = late.next().await {
                event.expect("second feedback succeeds after redial");
            }
            assert_eq!(
                affinity.skydive_active_resource_count(),
                2,
                "pending={pending}, cancel={cancel}"
            );
            execute_skydive(&provider, feedback(), preferred())
                .await
                .expect("release fresh call");
            assert_eq!(affinity.skydive_active_resource_count(), 0);
        }
    }

    // 首拨失败时即使反馈仍在途，也应回滚带挂断标记的预占
    let mut failed_dial = Arc::clone(&provider)
        .execute(
            skydive_request(
                "skydive-realtime-sd",
                None,
                &closing_headers,
                Bytes::from_static(b"v=0\r\na=fail-pending-500\r\n"),
            ),
            preferred(),
        )
        .await
        .expect("reserve a failing dial");
    let mut hangup = Arc::clone(&provider)
        .execute(feedback(), preferred())
        .await
        .expect("begin feedback before dial failure");
    let mut failed_status = None;
    while let Some(event) = failed_dial.next().await {
        if let Err(error) = event {
            failed_status = error.upstream_status();
        }
    }
    assert_eq!(failed_status, Some(500));
    assert_eq!(affinity.skydive_active_resource_count(), 0);
    while let Some(event) = hangup.next().await {
        event.expect("complete feedback after failed dial");
    }
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 反馈失败不能撤销已在途的首拨
    let mut initial = Arc::clone(&provider)
        .execute(dial(), preferred())
        .await
        .expect("reserve dial before failed feedback");
    let failed = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &closing_headers,
            Bytes::from_static(b"{\"fail_503\":true}"),
        ),
        preferred(),
    )
    .await
    .expect_err("feedback fails before the initial SDP returns");
    assert_eq!(failed.upstream_status(), Some(503));
    while let Some(event) = initial.next().await {
        event.expect("finish pending dial after failed feedback");
    }
    assert_eq!(affinity.skydive_active_resource_count(), 2);
    execute_skydive(&provider, feedback(), preferred())
        .await
        .expect("release the established call");
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 反馈入场后首拨先成功，失败或取消的反馈不能让活跃通话留在 Closing
    for cancel in [false, true] {
        let (primary, _, _, _) = execute_skydive(&provider, dial(), preferred())
            .await
            .expect("establish the primary binding");
        execute_skydive(&provider, feedback(), preferred())
            .await
            .expect("free primary");
        let primary = ProviderAccountId::new(primary).expect("primary account");
        leases
            .busy_accounts
            .lock()
            .expect("busy accounts")
            .insert(primary.clone());
        let mut initial = Arc::clone(&provider)
            .execute(dial(), preferred())
            .await
            .expect("reserve dial on fallback");
        let fallback = initial.metadata().provider_account_id().clone();
        assert_ne!(primary, fallback);
        let attempt = preferred();
        let cancellation = attempt.cancellation().clone();
        let mut hangup = Arc::clone(&provider)
            .execute(
                skydive_request(
                    "skydive-feedback-complete",
                    None,
                    &closing_headers,
                    Bytes::from_static(br#"{"fail_503":true}"#),
                ),
                attempt,
            )
            .await
            .expect("capture fallback during dial");
        while let Some(event) = initial.next().await {
            event.expect("establish call before feedback completes");
        }
        leases
            .busy_accounts
            .lock()
            .expect("busy accounts")
            .remove(&primary);
        if cancel {
            cancellation.cancel();
        }
        let mut failure = None;
        while let Some(event) = hangup.next().await {
            if let Err(error) = event {
                failure = Some(error);
            }
        }
        let error = failure.expect("feedback did not complete");
        if !cancel {
            assert_eq!(error.upstream_status(), Some(503));
        }
        let (reneg, _, _, _) = execute_skydive(&provider, dial(), preferred())
            .await
            .expect("renegotiate after failed feedback");
        assert_eq!(
            reneg,
            fallback.as_str(),
            "failed feedback must preserve the live owner"
        );
        execute_skydive(&provider, feedback(), preferred())
            .await
            .expect("free fallback");
        assert_eq!(affinity.skydive_active_resource_count(), 0);
    }

    // 重拨暂时覆盖原占用时，先失败的反馈必须能撤销原标记，重拨再失败应恢复 Active
    for failed_read in [0, 1, 2, 3] {
        let (primary, _, _, _) = execute_skydive(&provider, dial(), preferred())
            .await
            .expect("original call");
        let original = scope_for_accounts(
            &[&primary],
            GroupPermissions::default(),
            AccountModelAccess::all(),
        );
        let same_account = || attempt_for(KEY_A, original.clone(), AccountAffinity::Preferred);
        let mut failed_feedback = Arc::clone(&provider)
            .execute(
                skydive_request(
                    "skydive-feedback-complete",
                    None,
                    &closing_headers,
                    Bytes::from_static(br#"{"hold":"closing-race","fail_503":true}"#),
                ),
                same_account(),
            )
            .await
            .expect("begin feedback");
        let failing_dial = || {
            skydive_request(
                "skydive-realtime-sd",
                None,
                &closing_headers,
                Bytes::from_static(b"v=0\r\na=fail-pending-500\r\n"),
            )
        };
        let mut failed_redial = Arc::clone(&provider)
            .execute(failing_dial(), same_account())
            .await
            .expect("begin redial");
        for (stream, status) in [(&mut failed_feedback, 503), (&mut failed_redial, 500)] {
            if status == 503 {
                // 上游已收到挂断，再让失败后的标记撤销分别遇到一次读或写故障
                tokio::select! {
                    () = closing_fb_entered.notified() => {}
                    _ = stream.next() => panic!("expected feedback to reach upstream"),
                }
                if failed_read % 2 == 0 {
                    affinity
                        .fail_resource_read_at
                        .store(1, std::sync::atomic::Ordering::Relaxed);
                } else {
                    affinity
                        .fail_resource_replaces
                        .store(1, std::sync::atomic::Ordering::Relaxed);
                }
                closing_fb_release.notify_one();
            } else {
                // 跳过发包前的占用、主归属与挂断读取，再分别让预占读取、恢复前检查和恢复后复核失败一次
                if failed_read > 0 {
                    affinity
                        .fail_resource_read_at
                        .store(3 + failed_read, std::sync::atomic::Ordering::Relaxed);
                }
            }
            let mut failed_status = None;
            while let Some(event) = stream.next().await {
                if let Err(error) = event {
                    failed_status = error.upstream_status();
                }
            }
            assert_eq!(failed_status, Some(status));
        }
        assert_eq!(
            affinity
                .fail_resource_read_at
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        assert_eq!(
            affinity.skydive_active_resource_count(),
            2,
            "rollback read {failed_read}"
        );
        let mut reneg = Arc::clone(&provider)
            .execute(failing_dial(), same_account())
            .await
            .expect("retry ICE after rollback");
        assert_eq!(
            affinity.skydive_active_resource_count(),
            2,
            "an ICE request must reuse the restored call without a new pending index"
        );
        let mut ice = None;
        while let Some(event) = reneg.next().await {
            if let Err(error) = event {
                ice = Some(error);
            }
        }
        let ice = ice.expect("failed renegotiation");
        assert_eq!(ice.upstream_status(), Some(500));
        assert!(
            ice.retry_is_prohibited(),
            "restored call must retain renegotiation semantics"
        );
        execute_skydive(&provider, feedback(), same_account())
            .await
            .expect("release restored call");
        assert_eq!(affinity.skydive_active_resource_count(), 0);
    }

    // Attempt 未返回时同一会话的反馈也只能命中首拨预占的账号
    for rewrite in [None, Some(closing_headers[0].1)] {
        let ingress = if rewrite.is_some() {
            &[(
                "session-id",
                b"0195f3c0-0000-7000-8000-0000000001d1" as &[u8],
            )][..]
        } else {
            &closing_headers[..]
        };
        let hangup = || {
            skydive_request(
                "skydive-feedback-complete",
                None,
                ingress,
                Bytes::from_static(b"{}"),
            )
        };
        let hangup_attempt = || {
            attempt_with_middleware_and_rpm(
                KEY_A,
                dual_scope.clone(),
                AccountAffinity::Preferred,
                0,
                rewrite.map(|session_id| {
                    Arc::new(AttemptSessionRewriter { session_id }) as Arc<dyn MiddlewarePlan>
                }),
            )
        };
        for delayed in [false, true] {
            let entered = Arc::new(tokio::sync::Notify::new());
            let resume = Arc::new(tokio::sync::Notify::new());
            let attempt = attempt_with_middleware_and_rpm(
                KEY_A,
                dual_scope.clone(),
                AccountAffinity::Preferred,
                0,
                Some(Arc::new(AttemptBarrierPassthrough {
                    rewrite,
                    entered: Arc::clone(&entered),
                    release: Arc::clone(&resume),
                })),
            );
            let p = Arc::clone(&provider);
            let offer = skydive_request(
                "skydive-realtime-sd",
                None,
                ingress,
                Bytes::from_static(b"v=0\r\n"),
            );
            let dialing = tokio::spawn(async move { execute_skydive(&p, offer, attempt).await });
            entered.notified().await;
            let reserved = leases
                .requests
                .lock()
                .expect("leases")
                .last()
                .expect("first lease")
                .account_id()
                .clone();
            leases
                .busy_accounts
                .lock()
                .expect("busy accounts")
                .insert(reserved.clone());
            let blocked = execute_skydive(&provider, hangup(), hangup_attempt()).await;
            leases
                .busy_accounts
                .lock()
                .expect("busy accounts")
                .remove(&reserved);
            assert_eq!(
                blocked
                    .expect_err("feedback cannot escape during Attempt")
                    .kind(),
                ProviderErrorKind::AccountCapacityUnavailable
            );
            let mut early = Arc::clone(&provider)
                .execute(hangup(), hangup_attempt())
                .await
                .expect("hang up during Attempt");
            assert_eq!(early.metadata().provider_account_id(), &reserved);
            if !delayed {
                while let Some(event) = early.next().await {
                    event.expect("early feedback");
                }
            }
            resume.notify_one();
            let first = tokio::select! {
                _ = entered.notified() => panic!("feedback already captured the reserved account, rewrite={rewrite:?}, delayed={delayed}"),
                result = dialing => result.expect("join reserved call"),
            };
            if delayed {
                let (account, _, _, _) = first.expect("complete first SDP");
                assert_eq!(account, reserved.as_str());
                execute_skydive(&provider, dial(), preferred())
                    .await
                    .expect("redial after early feedback");
                while let Some(event) = early.next().await {
                    event.expect("delayed feedback");
                }
                assert_eq!(
                    affinity.skydive_active_resource_count(),
                    2,
                    "feedback registered during Attempt must not release the redial"
                );
                execute_skydive(&provider, feedback(), preferred())
                    .await
                    .expect("release redial");
            } else {
                assert_eq!(
                    first.expect_err("hangup precedes SDP").send_state(),
                    gateway_core::upstream::UpstreamSendState::NotSent
                );
            }
            assert_eq!(affinity.skydive_active_resource_count(), 0);
        }
    }

    // 新首拨仍为 Pending 时成功挂断，较早在另一账号发出的慢首拨也不能重新登记归属
    let older = Arc::clone(&provider)
        .execute(dial(), preferred())
        .await
        .expect("reserve older dial");
    let newer = Arc::clone(&provider)
        .execute(dial(), preferred())
        .await
        .expect("reserve newer dial");
    let newer_id = newer.metadata().provider_account_id();
    assert_ne!(older.metadata().provider_account_id(), newer_id);
    let newer_scope = scope_for_accounts(
        &[newer_id.as_str()],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let (released, _, _, _) = execute_skydive(
        &provider,
        feedback(),
        attempt_for(KEY_A, newer_scope, AccountAffinity::Preferred),
    )
    .await
    .expect("hang up newer Pending before both SDP responses");
    assert_eq!(released, newer_id.as_str());
    assert_eq!(
        affinity.skydive_active_resource_count(),
        0,
        "all confirmed offers covered by the hangup must be released before polling them"
    );
    for stream in [newer, older] {
        assert_closed_before_send(stream).await;
    }
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 首拨在 Attempt 中等待时，新通话已在另一账号建连并挂断，旧请求恢复后不能重建占用
    for rewrite in [None, Some(closing_headers[0].1)] {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let attempt = attempt_with_middleware_and_rpm(
            KEY_A,
            dual_scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(Arc::new(AttemptBarrierPassthrough {
                rewrite,
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            })),
        );
        let earlier = if rewrite.is_some() {
            skydive_request(
                "skydive-realtime-sd",
                None,
                &[("session-id", b"0195f3c0-0000-7000-8000-0000000001a1")],
                Bytes::from_static(b"v=0\r\n"),
            )
        } else {
            dial()
        };
        let slow_provider = Arc::clone(&provider);
        let waiting =
            tokio::spawn(async move { execute_skydive(&slow_provider, earlier, attempt).await });
        entered.notified().await;
        let (newer, _, _, _) = execute_skydive(&provider, dial(), preferred())
            .await
            .expect("establish a later call while the first dial waits in Attempt");
        let (closed, _, _, _) = execute_skydive(&provider, feedback(), preferred())
            .await
            .expect("release the later call before resuming Attempt");
        assert_eq!(newer, closed);
        release.notify_one();
        let stale = waiting
            .await
            .expect("join earlier call")
            .expect_err("a closed session must reject the earlier dial before sending");
        assert_eq!(stale.kind(), ProviderErrorKind::AccountCapacityUnavailable);
        assert_eq!(
            stale.send_state(),
            gateway_core::upstream::UpstreamSendState::NotSent
        );
        assert_eq!(
            affinity.skydive_active_resource_count(),
            0,
            "late Attempt must not revive the closed session, rewrite={rewrite:?}"
        );
    }

    // S 的反馈不能清除等待改写的首拨。T 的索引已发布但账号尚未确认时，直传和改写到 T 均要命中首拨
    let target = b"0195f3c0-0000-7000-8000-0000000001a2".as_slice();
    let other = b"0195f3c0-0000-7000-8000-0000000001a3".as_slice();
    for early in [Some(target), Some(other), None] {
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let barrier = Arc::new(AttemptBarrierPassthrough {
            entered: Arc::clone(&entered),
            release: Arc::clone(&resume),
            rewrite: Some(target),
        });
        let attempt = attempt_with_middleware_and_rpm(
            KEY_A,
            dual_scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(barrier),
        );
        let p = Arc::clone(&provider);
        let offer = dial();
        let rewritten = tokio::spawn(async move { execute_skydive(&p, offer, attempt).await });
        entered.notified().await;
        let reserved = leases
            .requests
            .lock()
            .expect("leases")
            .last()
            .expect("reserved")
            .account_id()
            .clone();
        execute_skydive(&provider, feedback(), preferred())
            .await
            .expect("unrelated S feedback");
        let hangup = |session| {
            skydive_request(
                "skydive-feedback-complete",
                None,
                &[("session-id", session)],
                Bytes::from_static(b"{}"),
            )
        };
        if let Some(session) = early {
            let (indexed, confirm) = affinity.after_resource_replace.arm();
            resume.notify_one();
            indexed.notified().await;
            let attempt = attempt_with_middleware_and_rpm(
                KEY_A,
                dual_scope.clone(),
                AccountAffinity::Preferred,
                0,
                (session != target).then(|| {
                    Arc::new(AttemptSessionRewriter { session_id: target })
                        as Arc<dyn MiddlewarePlan>
                }),
            );
            let (released, status, _, _) = execute_skydive(&provider, hangup(session), attempt)
                .await
                .expect("feedback while confirmation is pending");
            assert_eq!(status, Some(204));
            assert_eq!(
                released,
                reserved.as_str(),
                "indexed target must not use the spare account"
            );
            confirm.notify_one();
            let error = rewritten
                .await
                .expect("join dial")
                .expect_err("T was closed before confirmation");
            assert_eq!(
                error.send_state(),
                gateway_core::upstream::UpstreamSendState::NotSent
            );
        } else {
            resume.notify_one();
            let (owner, _, _, _) = rewritten
                .await
                .expect("join rewritten call")
                .expect("T may still connect");
            let (released, _, _, _) = execute_skydive(&provider, hangup(target), preferred())
                .await
                .expect("close T");
            assert_eq!(owner, released);
        }
        assert_eq!(affinity.skydive_active_resource_count(), 0);
    }

    // 首拨完成预占确认但尚未复查关闭记录，此时挂断成功且下一次读取失败
    let entered = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let attempt = attempt_with_middleware_and_rpm(
        KEY_A,
        dual_scope.clone(),
        AccountAffinity::Preferred,
        0,
        Some(Arc::new(AttemptBarrierPassthrough {
            rewrite: None,
            entered: Arc::clone(&entered),
            release: Arc::clone(&resume),
        })),
    );
    let p = Arc::clone(&provider);
    let offer = dial();
    let waiting = tokio::spawn(async move { execute_skydive(&p, offer, attempt).await });
    entered.notified().await;
    let (confirmed, acknowledge) = affinity.after_resource_replace.arm();
    resume.notify_one();
    confirmed.notified().await;
    execute_skydive(&provider, feedback(), preferred())
        .await
        .expect("close before confirmation returns");
    affinity
        .fail_resource_read_at
        .store(1, std::sync::atomic::Ordering::Relaxed);
    acknowledge.notify_one();
    let error = waiting
        .await
        .expect("join offer")
        .expect_err("unverified offer must not be sent");
    assert_eq!(
        error.kind(),
        ProviderErrorKind::ProviderInfrastructureUnavailable
    );
    assert_eq!(
        error.send_state(),
        gateway_core::upstream::UpstreamSendState::NotSent
    );
    assert!(error.retry_is_prohibited());
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 旧首拨检查完关闭水位、尚未创建归属时，另一账号上的新通话已建连并挂断
    // 写入后分别注入关闭记录和活跃占用的读取故障，两者均不能留下未复核的归属
    for fail_at in [0, 1, 2] {
        let mut older = Arc::clone(&provider)
            .execute(dial(), preferred())
            .await
            .expect("reserve older dial before owner creation");
        let older_id = older.metadata().provider_account_id().clone();
        let (creating, resume) = affinity.before_resource_create.arm();
        let older_dial = tokio::spawn(async move {
            while let Some(event) = older.next().await {
                event?;
            }
            Ok::<(), ProviderError>(())
        });
        creating.notified().await;
        if fail_at != 2 {
            leases
                .busy_accounts
                .lock()
                .expect("busy accounts")
                .insert(older_id.clone());
            let (newer_id, _, _, _) = execute_skydive(&provider, dial(), preferred())
                .await
                .expect("newer dial on another account");
            assert_ne!(newer_id, older_id.as_str());
            let (released, _, _, _) = execute_skydive(&provider, feedback(), preferred())
                .await
                .expect("hang up newer call before older owner CAS");
            assert_eq!(released, newer_id);
            leases
                .busy_accounts
                .lock()
                .expect("busy accounts")
                .remove(&older_id);
        }
        affinity
            .fail_resource_read_at
            .store(fail_at, std::sync::atomic::Ordering::Relaxed);
        resume.notify_one();
        let result = older_dial.await.expect("join delayed owner creation");
        if fail_at == 0 {
            result.expect("finish superseded dial");
        } else {
            let error = result.expect_err("unverified owner must not be installed");
            assert_eq!(
                error.kind(),
                ProviderErrorKind::ProviderInfrastructureUnavailable
            );
            assert_eq!(
                error.send_state(),
                gateway_core::upstream::UpstreamSendState::Sent
            );
            assert!(error.retry_is_prohibited());
        }
        assert_eq!(affinity.skydive_active_resource_count(), 0);
    }

    // 3. 迟到 409 隔离：旧通话重协商慢返回 409 时，既不能在已挂断空闲账号上补写 Conflict，也不能把同会话新重拨通话覆盖为 Conflict
    let c409_headers = [(
        "session-id",
        b"0195f3c0-0000-7000-8000-000000000103" as &[u8],
    )];
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &c409_headers,
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("establish call before idle 409 race");

    let provider_for_409_idle = Arc::clone(&provider);
    let scope_for_409_idle = single_scope.clone();
    let delayed_409_idle = tokio::spawn(async move {
        let headers = [(
            "session-id",
            b"0195f3c0-0000-7000-8000-000000000103" as &[u8],
        )];
        execute_skydive(
            &provider_for_409_idle,
            skydive_request(
                "skydive-realtime-sd",
                None,
                &headers,
                Bytes::from_static(b"v=0\r\na=delayed-409-idle\r\n"),
            ),
            attempt_for(KEY_A, scope_for_409_idle, AccountAffinity::Strict),
        )
        .await
    });
    reneg_409_idle_entered.notified().await;

    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-000000000103"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("hangup call before delayed 409 returns");

    reneg_409_idle_release.notify_one();
    let err_409_idle = delayed_409_idle
        .await
        .expect("join delayed 409 idle")
        .expect_err("delayed 409 idle error");
    assert_eq!(err_409_idle.upstream_status(), Some(409));
    assert_eq!(
        affinity.skydive_active_resource_count(),
        0,
        "delayed 409 from ended call renegotiation must not create Conflict on idle account"
    );

    // 挂断并立即在同一账号重拨建立新通话后，旧通话迟到重协商返回 409 同样不能污染新通话的 Active 占用
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &c409_headers,
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("establish call 1 before redial 409 race");

    let provider_for_409_redial = Arc::clone(&provider);
    let scope_for_409_redial = single_scope.clone();
    let delayed_409_redial = tokio::spawn(async move {
        let headers = [(
            "session-id",
            b"0195f3c0-0000-7000-8000-000000000103" as &[u8],
        )];
        execute_skydive(
            &provider_for_409_redial,
            skydive_request(
                "skydive-realtime-sd",
                None,
                &headers,
                Bytes::from_static(b"v=0\r\na=delayed-409-redial\r\n"),
            ),
            attempt_for(KEY_A, scope_for_409_redial, AccountAffinity::Strict),
        )
        .await
    });
    reneg_409_redial_entered.notified().await;

    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-000000000103"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("hangup call 1");
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &c409_headers,
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("redial call 2 before old 409 arrives");

    reneg_409_redial_release.notify_one();
    let err_409_redial = delayed_409_redial
        .await
        .expect("join delayed 409 redial")
        .expect_err("delayed 409 redial error");
    assert_eq!(err_409_redial.upstream_status(), Some(409));

    // 若新通话被误覆盖为 Conflict，此处同会话重协商会因 Conflict 冷却被 503 拦截；保持 Active 则正常返回 201
    let (_, c2_reneg_status, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &c409_headers,
            Bytes::from_static(b"v=0\r\na=call2-reneg\r\n"),
        ),
        attempt_for(KEY_A, single_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("call 2 active state must survive delayed 409 from call 1");
    assert_eq!(c2_reneg_status, Some(201));

    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-000000000103"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, single_scope, AccountAffinity::Strict),
    )
    .await
    .expect("release call 2");
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 4. 跨实例共享存储单调代数围栏与已关闭水位：两个独立 CodexProvider 实例共享同一存储时，
    // 慢首拨不得覆盖另一实例已建连（甚至已挂断关闭）的新首拨，但若后发起的首拨失败 500，先发起的首拨返回 201 仍须正常登记归属
    let provider_node_b = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("http://{barrier_addr}/backend-api"),
        Arc::clone(&leases),
    );
    let provider_for_older = Arc::clone(&provider);
    let scope_for_older = dual_scope.clone();
    let older_dial = tokio::spawn(async move {
        execute_skydive(
            &provider_for_older,
            skydive_request(
                "skydive-realtime-sd",
                None,
                &[("session-id", b"0195f3c0-0000-7000-8000-000000000104")],
                Bytes::from_static(b"v=0\r\na=older-initial-dial\r\n"),
            ),
            attempt_for(KEY_A, scope_for_older, AccountAffinity::Preferred),
        )
        .await
    });
    older_dial_entered.notified().await;

    // 另一网关实例 provider_node_b 发起同会话新首拨，自动避开 Pending 账号切到空闲账号并分配更高共享 generation
    let (newer_acct, _, _, _) = execute_skydive(
        &provider_node_b,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-000000000104")],
            Bytes::from_static(b"v=0\r\na=newer-initial-dial\r\n"),
        ),
        attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("node_b newer dial steers away from Pending account and commits higher generation");

    older_dial_release.notify_one();
    let (older_acct, older_status, _, _) = older_dial
        .await
        .expect("join older dial")
        .expect("older dial 201");
    assert_eq!(older_status, Some(201));
    assert_ne!(older_acct, newer_acct);

    // 旧首拨发现更高代数归属后必须自清理 older_acct 上的被取代占用，KEY_B 可立即使用 older_acct
    let older_only_scope = scope_for_accounts(
        &[older_acct.as_str()],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    execute_skydive(
        &provider_node_b,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-000000000105")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_B, older_only_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("superseded older account occupancy self-cleaned after generation fence");
    execute_skydive(
        &provider_node_b,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-000000000105"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_B, older_only_scope, AccountAffinity::Strict),
    )
    .await
    .expect("cleanup key_b on older_acct");

    // 会话主归属仍指向 newer_acct，挂断反馈准确命中并释放 newer_acct
    let (final_fb_acct, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-000000000104"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("feedback hits newer_acct preserved by generation fence");
    assert_eq!(final_fb_acct, newer_acct);
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 若后发起的并发首拨在另一实例上失败 500（未建连也未推进 last_closed），先发起的慢首拨返回 201 时必须正常保留活跃占用与归属
    let provider_for_survivor = Arc::clone(&provider);
    let scope_for_survivor = dual_scope.clone();
    let survivor_dial = tokio::spawn(async move {
        execute_skydive(
            &provider_for_survivor,
            skydive_request(
                "skydive-realtime-sd",
                None,
                &[("session-id", b"0195f3c0-0000-7000-8000-000000000106")],
                Bytes::from_static(b"v=0\r\na=older-initial-dial\r\n"),
            ),
            attempt_for(KEY_A, scope_for_survivor, AccountAffinity::Preferred),
        )
        .await
    });
    older_dial_entered.notified().await;

    let failed_newer = execute_skydive(
        &provider_node_b,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-000000000106")],
            Bytes::from_static(b"v=0\r\na=fail-pending-500\r\n"),
        ),
        attempt_for(KEY_A, dual_scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect_err("newer concurrent dial fails 500");
    assert_eq!(failed_newer.upstream_status(), Some(500));

    older_dial_release.notify_one();
    let (survivor_acct, survivor_status, _, _) = survivor_dial
        .await
        .expect("join survivor dial")
        .expect("survivor dial 201");
    assert_eq!(survivor_status, Some(201));

    let (survivor_fb_acct, _, _, _) = execute_skydive(
        &provider_node_b,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-000000000106"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, dual_scope, AccountAffinity::Preferred),
    )
    .await
    .expect("survivor call owner pinned and released across instances");
    assert_eq!(survivor_fb_acct, survivor_acct);
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 5. Closing 期间同会话重拨失败回滚必须恢复原 Closing 占用（而非删空），以防在途慢 feedback 随后返回 503 时丢失原占用；
    // 同时活跃通话重协商遇上游 5xx 必须禁止跨号重试
    let single_restore_scope = scope_for_accounts(
        &[FIRST],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let restore_headers = [(
        "session-id",
        b"0195f3c0-0000-7000-8000-000000000107" as &[u8],
    )];
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &restore_headers,
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, single_restore_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("establish call before closing rollback test");

    let reneg_500 = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &restore_headers,
            Bytes::from_static(b"v=0\r\na=fail-pending-500\r\n"),
        ),
        attempt_for(KEY_A, single_restore_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect_err("active renegotiation 500");
    assert!(
        reneg_500.retry_is_prohibited(),
        "in-call ICE renegotiation failure must prohibit cross-account Coordinator replay"
    );

    let provider_for_503_fb = Arc::clone(&provider);
    let scope_for_503_fb = single_restore_scope.clone();
    let slow_503_fb = tokio::spawn(async move {
        execute_skydive(
            &provider_for_503_fb,
            skydive_request(
                "skydive-feedback-complete",
                None,
                &[
                    ("session-id", b"0195f3c0-0000-7000-8000-000000000107"),
                    ("content-type", b"application/json"),
                ],
                Bytes::from_static(b"{\"hold\":\"closing-race\",\"fail_503\":true}"),
            ),
            attempt_for(KEY_A, scope_for_503_fb, AccountAffinity::Strict),
        )
        .await
    });
    closing_fb_entered.notified().await;

    // F1 已将占用置为 Closing 并在途挂起，此时同会话重拨 D2 上游失败 500 回滚
    let failed_redial = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &restore_headers,
            Bytes::from_static(b"v=0\r\na=fail-pending-500\r\n"),
        ),
        attempt_for(KEY_A, single_restore_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect_err("redial during Closing fails 500");
    assert_eq!(failed_redial.upstream_status(), Some(500));

    closing_fb_release.notify_one();
    let fb_503_err = slow_503_fb
        .await
        .expect("join slow 503 feedback")
        .expect_err("feedback fails 503");
    assert_eq!(fb_503_err.upstream_status(), Some(503));

    // 原 Closing 占用必须已由 D2 回滚恢复，异会话 KEY_B 仍不可抢占 FIRST，直至 KEY_A 成功重试 feedback 204
    let foreign_still_blocked = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-000000000108")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_B, single_restore_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect_err("restored Closing occupancy must block foreign session after feedback 503");
    assert_eq!(
        foreign_still_blocked.kind(),
        ProviderErrorKind::AccountCapacityUnavailable
    );

    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-000000000107"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_for(KEY_A, single_restore_scope, AccountAffinity::Strict),
    )
    .await
    .expect("retry feedback 204 releases restored Closing occupancy");
    assert_eq!(affinity.skydive_active_resource_count(), 0);
    barrier_server.abort();
}

#[tokio::test]
async fn skydive_shared_ingress_retains_feedback_for_the_unconfirmed_dial() {
    let store = Arc::new(MemoryAccountStore::default());
    let accounts = [
        "acct_01",
        "acct_02",
        "acct_03",
        "acct_04",
        "acct_05",
        "acct_06",
        "acct_07",
        "acct_08",
        "acct_09",
        "acct_spare",
    ];
    for id in accounts {
        seed_oauth_with_plan(&store, id, Some("plus")).await;
    }
    let scope = scope_for_accounts(
        &accounts,
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .expect(35)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(30)
        .mount(&upstream)
        .await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let leases = Arc::new(TestLeaseCoordinator::default());
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("{}/backend-api", upstream.uri()),
        Arc::clone(&leases),
    );
    let dial = || {
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        )
    };
    let hangup = || {
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[],
            Bytes::from_static(b"{}"),
        )
    };
    let attempt = |session_id: &'static [u8]| {
        attempt_with_middleware_and_rpm(
            KEY_A,
            scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(Arc::new(AttemptSessionRewriter { session_id })),
        )
    };
    let entered = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let first = b"0195f3c0-0000-7000-8000-000000000401";
    let delayed = attempt_with_middleware_and_rpm(
        KEY_A,
        scope.clone(),
        AccountAffinity::Preferred,
        0,
        Some(Arc::new(AttemptBarrierPassthrough {
            rewrite: Some(first),
            entered: Arc::clone(&entered),
            release: Arc::clone(&resume),
        })),
    );
    let node = Arc::clone(&provider);
    let offer = dial();
    let slow = tokio::spawn(async move { execute_skydive(&node, offer, delayed).await });
    entered.notified().await;
    let original = leases
        .requests
        .lock()
        .expect("leases")
        .last()
        .expect("first lease")
        .account_id()
        .clone();

    // 最早一路还没有生效会话，其余八路已改写但尚未收到 201，池中另留一个空闲账号
    let other_sessions = [
        b"0195f3c0-0000-7000-8000-000000000402",
        b"0195f3c0-0000-7000-8000-000000000403",
        b"0195f3c0-0000-7000-8000-000000000404",
        b"0195f3c0-0000-7000-8000-000000000405",
        b"0195f3c0-0000-7000-8000-000000000406",
        b"0195f3c0-0000-7000-8000-000000000407",
        b"0195f3c0-0000-7000-8000-000000000408",
        b"0195f3c0-0000-7000-8000-000000000409",
    ];
    let mut calls = Vec::new();
    for session in other_sessions {
        let stream = Arc::clone(&provider)
            .execute(dial(), attempt(session))
            .await
            .expect("reserve another call");
        calls.push((session, stream));
    }
    // 挂断未改写的入站会话不能删除仍在等待确认的入口，随后按改写目标挂断仍须命中原账号
    let direct = || attempt_for(KEY_A, scope.clone(), AccountAffinity::Preferred);
    let (ingress_owner, _, _, _) = execute_skydive(&provider, hangup(), direct())
        .await
        .expect("unrewritten feedback");
    assert_eq!(ingress_owner, original.as_str());
    let (released, _, _, _) = execute_skydive(&provider, hangup(), attempt(first))
        .await
        .expect("early hangup");
    assert_eq!(
        released,
        original.as_str(),
        "must not send to the spare account"
    );
    resume.notify_one();
    let stopped = slow
        .await
        .expect("join slow dial")
        .expect_err("already closed");
    assert_eq!(
        stopped.send_state(),
        gateway_core::upstream::UpstreamSendState::NotSent
    );
    for (session, mut stream) in calls {
        let owner = stream.metadata().provider_account_id().clone();
        while let Some(event) = stream.next().await {
            event.expect("finish distinct dial");
        }
        let (released, _, _, _) = execute_skydive(&provider, hangup(), attempt(session))
            .await
            .expect("hang up distinct call");
        assert_eq!(released, owner.as_str());
    }
    assert_eq!(affinity.skydive_active_resource_count(), 0);
    // 第一路仍在通话但提示已被淘汰，剩余唯一提示的账号繁忙时也必须能收到第一路的反馈
    for refill in [false, true] {
        let (evicted, _, _, _) = execute_skydive(&provider, dial(), attempt(first))
            .await
            .expect("first call");
        let mut visible = Vec::new();
        for session in other_sessions {
            let (owner, _, _, _) = execute_skydive(&provider, dial(), attempt(session))
                .await
                .expect("one more alias");
            visible.push((session, owner));
        }
        let (last, mut last_owner) = visible.pop().expect("ninth call");
        for (session, owner) in visible {
            let (released, _, _, _) = execute_skydive(&provider, hangup(), attempt(session))
                .await
                .expect("close middle call");
            assert_eq!(released, owner);
        }
        if refill {
            // 已知条目全部释放后，再写入一个新条目也不代表索引已经完整
            execute_skydive(&provider, hangup(), attempt(last))
                .await
                .expect("close last visible call");
            (last_owner, _, _, _) = execute_skydive(&provider, dial(), attempt(last))
                .await
                .expect("insert one new alias");
        }
        assert_ne!(evicted, last_owner);
        let busy = ProviderAccountId::new(last_owner.clone()).expect("last account");
        leases
            .busy_accounts
            .lock()
            .expect("busy")
            .insert(busy.clone());
        let (released, _, _, _) = execute_skydive(&provider, hangup(), attempt(first))
            .await
            .expect("evicted call must remain reachable");
        assert_eq!(released, evicted);
        leases.busy_accounts.lock().expect("busy").remove(&busy);
        let (released, _, _, _) = execute_skydive(&provider, hangup(), attempt(last))
            .await
            .expect("release last call");
        assert_eq!(released, last_owner);
        assert_eq!(affinity.skydive_active_resource_count(), 0);
    }

    // 同一生效会话的八个预占均无备用索引时，第九个在发送前失败，已有预占仍可完成
    let mut pending = Vec::new();
    for _ in 0..8 {
        pending.push(
            Arc::clone(&provider)
                .execute(dial(), direct())
                .await
                .expect("pending on the same session"),
        );
    }
    let error = Arc::clone(&provider)
        .execute(dial(), direct())
        .await
        .err()
        .expect("all index slots are live");
    assert_eq!(error.kind(), ProviderErrorKind::AccountCapacityUnavailable);
    assert_eq!(
        error.send_state(),
        gateway_core::upstream::UpstreamSendState::NotSent
    );
    for mut stream in pending {
        while let Some(event) = stream.next().await {
            event.expect("preserved dial");
        }
    }
    execute_skydive(&provider, hangup(), direct())
        .await
        .expect("close the latest generation");
    assert_eq!(affinity.skydive_active_resource_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn skydive_dial_sequence_covers_shortened_and_maximum_affinity_lifetimes() {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("pro")).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    affinity.enable_resource_ttl_expiration();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .expect(5)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(5)
        .mount(&upstream)
        .await;
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("{}/backend-api", upstream.uri()),
        Arc::new(TestLeaseCoordinator::default()),
    );
    let single = scope_for_accounts(
        &[FIRST],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let attempt = |hours| {
        AttemptContext::new(
            RequestAttemptContext::new(
                ModelRequestId::new("req_skydive_ttl").expect("request id"),
                ClientApiKeyId::new(KEY_A).expect("client key"),
            ),
            NonZeroU32::MIN,
            SystemTime::now() + Duration::from_secs(30),
            account_policy().with_session_affinity_ttl(Duration::from_secs(hours * 3600)),
            AccountAttemptContext::new(BTreeSet::new(), None, None)
                .with_account_scope(single.clone()),
            None,
            CancellationToken::new(),
        )
    };
    let first = b"0195f3c0-0000-7000-8000-000000000301";
    let second = b"0195f3c0-0000-7000-8000-000000000302";
    let max_hours = u64::from(gateway_core::account::MAX_SESSION_AFFINITY_TTL_HOURS);
    for (id, hours) in [
        (first, 24_u64),
        (second, 1),
        (first, 1),
        (first, max_hours),
        (first, 1),
    ] {
        let headers = [("session-id", id.as_slice())];
        execute_skydive(
            &provider,
            skydive_request(
                "skydive-realtime-sd",
                None,
                &headers,
                Bytes::from_static(b"v=0\r\n"),
            ),
            attempt(hours),
        )
        .await
        .expect("newer dial than the last closed call");
        assert!(
            affinity
                .resource_ttls()
                .into_iter()
                .all(|ttl| !ttl.is_zero() && ttl <= gateway_core::account::MAX_SESSION_AFFINITY_TTL),
            "Skydive must stay within the Redis TTL limit"
        );
        assert_eq!(affinity.skydive_active_resource_count(), 2);
        if hours == max_hours {
            tokio::time::advance(Duration::from_mins(5)).await;
        }
        execute_skydive(
            &provider,
            skydive_request(
                "skydive-feedback-complete",
                None,
                &headers,
                Bytes::from_static(b"{}"),
            ),
            attempt(hours),
        )
        .await
        .expect("close only the selected session");
        assert_eq!(affinity.skydive_active_resource_count(), 0);
        if id == second {
            tokio::time::advance(Duration::from_hours(4)).await;
        } else if hours == max_hours {
            // 已超过首拨入场时的计数寿命，关闭记录仍未过期
            tokio::time::advance(Duration::from_hours(max_hours) - Duration::from_mins(2)).await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn skydive_pending_reservation_renews_while_slow_initial_dial_is_alive() {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("pro")).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    affinity.enable_resource_ttl_expiration();
    let leases = Arc::new(TestLeaseCoordinator::default());

    let dial_entered = Arc::new(tokio::sync::Notify::new());
    let dial_release = Arc::new(tokio::sync::Notify::new());
    let dial_in = Arc::clone(&dial_entered);
    let dial_out = Arc::clone(&dial_release);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind slow dial upstream");
    let addr = listener.local_addr().expect("slow dial addr");
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let dial_in = Arc::clone(&dial_in);
            let dial_out = Arc::clone(&dial_out);
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0_u8; 2048];
                let n = socket.read(&mut buf).await.expect("read slow request");
                let text = String::from_utf8_lossy(&buf[..n]);
                if text.starts_with("POST /realtime/sd ") {
                    dial_in.notify_one();
                    dial_out.notified().await;
                    let body = "v=0\r\na=answer-slow\r\n";
                    let resp = format!(
                        "HTTP/1.1 201 Created\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    socket
                        .write_all(resp.as_bytes())
                        .await
                        .expect("write slow 201");
                } else {
                    socket
                        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                        .await
                        .expect("write slow feedback 204");
                }
            });
        }
    });

    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("http://{addr}/backend-api"),
        leases,
    );
    let single_scope = scope_for_accounts(
        &[FIRST],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let long_attempt = |key: &str, middleware| {
        AttemptContext::new(
            RequestAttemptContext::new(
                ModelRequestId::new("req_skydive_slow_pending").expect("request id"),
                ClientApiKeyId::new(key).expect("client key id"),
            )
            .with_middleware(
                middleware,
                Arc::from([]),
                "/v1/openai/realtime/sd".to_owned(),
                ClientTransport::HttpJson,
            ),
            NonZeroU32::MIN,
            SystemTime::now() + Duration::from_secs(3600),
            account_policy()
                .with_account_affinity(AccountAffinity::Strict)
                .with_migrate_session_on_account_loss(false)
                .with_session_affinity_ttl(Duration::from_secs(3600)),
            AccountAttemptContext::new(BTreeSet::new(), None, None)
                .with_account_scope(single_scope.clone()),
            None,
            CancellationToken::new(),
        )
    };

    let provider_for_slow = Arc::clone(&provider);
    let stage = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let barrier = Arc::new(AttemptBarrierPassthrough {
        rewrite: None,
        entered: Arc::clone(&stage),
        release: Arc::clone(&resume),
    });
    let slow_attempt = long_attempt(KEY_A, Some(freeze_skydive_attempt(barrier)));
    let long_deadline_attempt = |key: &str| long_attempt(key, None);
    let slow_dial = tokio::spawn(async move {
        execute_skydive(
            &provider_for_slow,
            skydive_request(
                "skydive-realtime-sd",
                None,
                &[("session-id", b"0195f3c0-0000-7000-8000-000000000201")],
                Bytes::from_static(b"v=0\r\n"),
            ),
            slow_attempt,
        )
        .await
    });
    // 在确认写入已生效但尚未返回时触发首次续期，旧版本 Touch 失败不能终止后续保活
    stage.notified().await;
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(19_900)).await;
    let (replaced, acknowledge) = affinity.after_resource_replace.arm();
    resume.notify_one();
    replaced.notified().await;
    tokio::time::advance(Duration::from_millis(200)).await;
    tokio::task::yield_now().await;
    acknowledge.notify_one();
    dial_entered.notified().await;

    // 推进虚拟时间共 75 秒（超过 60 秒初始 Pending TTL）：存活期 20 秒续期任务应持续 Touch 保活，禁止被其他会话抢占
    for _ in 0..3 {
        tokio::time::advance(Duration::from_secs(25)).await;
        tokio::task::yield_now().await;
    }
    assert!(
        affinity.resource_touch_count() >= 3,
        "Pending reservation must renew periodically while request is still in flight"
    );

    let foreign_blocked = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-000000000202")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        long_deadline_attempt(KEY_B),
    )
    .await
    .expect_err("renewed Pending reservation must continue blocking foreign dial past 60s");
    assert_eq!(
        foreign_blocked.kind(),
        ProviderErrorKind::AccountCapacityUnavailable
    );

    dial_release.notify_one();
    let (_, slow_status, _, slow_body) = slow_dial
        .await
        .expect("join slow dial")
        .expect("slow dial succeeds 201 after >60s");
    assert_eq!(slow_status, Some(201));
    assert_eq!(slow_body.as_ref(), b"v=0\r\na=answer-slow\r\n");

    // 晋升 Active 后同样保有排他占用，直至 feedback/complete 释放
    let still_active = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-000000000202")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        long_deadline_attempt(KEY_B),
    )
    .await
    .expect_err("promoted Active call must block foreign dial");
    assert_eq!(
        still_active.kind(),
        ProviderErrorKind::AccountCapacityUnavailable
    );

    // 若长通话超过 15 分钟 active_ttl 未重协商，占用自然到期后被 KEY_B 接手新通话，
    // 原通话持有者 KEY_A 在 owner_ttl (60m) 内提交挂断反馈仍须放行至原账号并清理自身 owner，且绝不误删 KEY_B 的新活跃占用
    tokio::time::advance(Duration::from_secs(16 * 60)).await;
    let provider_b_dial = Arc::clone(&provider);
    let b_attempt = long_deadline_attempt(KEY_B);
    let key_b_dial = tokio::spawn(async move {
        execute_skydive(
            &provider_b_dial,
            skydive_request(
                "skydive-realtime-sd",
                None,
                &[("session-id", b"0195f3c0-0000-7000-8000-000000000202")],
                Bytes::from_static(b"v=0\r\n"),
            ),
            b_attempt,
        )
        .await
    });
    dial_entered.notified().await;
    dial_release.notify_one();
    key_b_dial
        .await
        .expect("join key_b dial")
        .expect("key_b claims account after key_a 15m active_ttl expiry");

    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-000000000201"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        long_deadline_attempt(KEY_A),
    )
    .await
    .expect("pinned prior owner feedback succeeds even after account was claimed by key_b");

    // KEY_B 的活跃占用必须完好无损（异会话 KEY_C 仍被拒绝），随后 KEY_B 正常挂断清零
    let key_c_blocked = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("session-id", b"0195f3c0-0000-7000-8000-000000000203")],
            Bytes::from_static(b"v=0\r\n"),
        ),
        long_deadline_attempt(KEY_C),
    )
    .await
    .expect_err("key_b active occupancy must survive key_a late feedback");
    assert_eq!(
        key_c_blocked.kind(),
        ProviderErrorKind::AccountCapacityUnavailable
    );

    execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[
                ("session-id", b"0195f3c0-0000-7000-8000-000000000202"),
                ("content-type", b"application/json"),
            ],
            Bytes::from_static(b"{}"),
        ),
        long_deadline_attempt(KEY_B),
    )
    .await
    .expect("release key_b call");
    assert_eq!(affinity.skydive_active_resource_count(), 0);

    // 续期未能在 60 秒内完成，迟到的 201 不能在无占用时交付，也不能影响已接手的账号
    for takeover in [false, true] {
        let offer = || {
            skydive_request(
                "skydive-realtime-sd",
                None,
                &[("session-id", b"0195f3c0-0000-7000-8000-000000000204")],
                Bytes::from_static(b"v=0\r\n"),
            )
        };
        let p = Arc::clone(&provider);
        let attempt = long_deadline_attempt(KEY_A);
        let lost = tokio::spawn(async move { execute_skydive(&p, offer(), attempt).await });
        dial_entered.notified().await;
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::task::yield_now().await;
        let replacement = if takeover {
            Some(
                Arc::clone(&provider)
                    .execute(offer(), long_deadline_attempt(KEY_B))
                    .await
                    .expect("reclaim the expired reservation"),
            )
        } else {
            None
        };
        dial_release.notify_one();
        let error = lost
            .await
            .expect("join expired dial")
            .expect_err("must withhold an untracked 201");
        assert_eq!(
            error.kind(),
            ProviderErrorKind::ProviderInfrastructureUnavailable
        );
        assert_eq!(
            error.send_state(),
            gateway_core::upstream::UpstreamSendState::Sent
        );
        assert!(error.retry_is_prohibited());
        if let Some(mut stream) = replacement {
            dial_release.notify_one();
            while let Some(event) = stream.next().await {
                event.expect("the new reservation can still connect");
            }
            assert_eq!(affinity.skydive_active_resource_count(), 2);
            execute_skydive(
                &provider,
                skydive_request(
                    "skydive-feedback-complete",
                    None,
                    &[("session-id", b"0195f3c0-0000-7000-8000-000000000204")],
                    Bytes::from_static(b"{}"),
                ),
                long_deadline_attempt(KEY_B),
            )
            .await
            .expect("release replacement call");
        }
        assert_eq!(affinity.skydive_active_resource_count(), 0);
    }
    server.abort();
}

// 在最终出站阶段重定向，路由和请求头仍使用正式的 Statsig 域名
#[derive(Debug)]
struct StatsigLoopback {
    uri: String,
    rewrite: Option<&'static [u8]>,
}

impl MiddlewarePlan for StatsigLoopback {
    fn has_outbound(&self, _: &MiddlewareContext) -> bool {
        true
    }

    fn handle_outbound(
        &self,
        _: MiddlewareContext,
        mut request: outbound::Request,
        next: outbound::Next,
    ) -> BoxFuture<'static, Result<outbound::Request, MiddlewareError>> {
        let outbound::Target::Http { uri, .. } = &mut request.target else {
            panic!("HTTP target")
        };
        if uri.host() != Some("127.0.0.1") {
            assert_eq!(uri.host(), Some("ab.chatgpt.com"));
            assert_eq!(uri.scheme_str(), Some("https"));
            assert_eq!(uri.path(), "/v1/initialize");
            *uri = format!(
                "{}{}",
                self.uri,
                uri.path_and_query().expect("Statsig path")
            )
            .parse()
            .expect("loopback url");
        }
        next.run(request)
    }

    fn handle(
        &self,
        context: MiddlewareContext,
        request: MiddlewareRequest,
        next: MiddlewareNext,
    ) -> BoxFuture<'static, Result<MiddlewareResponse, MiddlewareError>> {
        if let Some(session_id) = self.rewrite {
            return AttemptSessionRewriter { session_id }.handle(context, request, next);
        }
        next.run(request)
    }
}

#[tokio::test]
async fn skydive_statsig_applies_json_privacy_once_after_account_alignment() {
    use crate::transport::privacy::rule;
    use gateway_core::settings::privacy::{PrivacyAction, PrivacyScope};
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("pro")).await;
    let server = MockServer::start().await;
    Mock::given(path("/v1/initialize"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;
    let provider = provider_with_base_url(&store, format!("{}/backend-api", server.uri()));
    let request = || {
        skydive_request(
            "skydive-ab-initialize",
            None,
            &[("x-skydive-client", b"ios")],
            Bytes::from_static(
                br#"{"user":{"userID":"foreign","custom":{"deviceName":"phone","keep":17}}}"#,
            ),
        )
    };
    let attempt = |edit| {
        privacy_attempt(
            "/v1/openai/ab/initialize",
            Some(Arc::new(StatsigLoopback {
                uri: server.uri(),
                rewrite: None,
            })),
            edit,
        )
    };
    let mut remove = rule(
        PrivacyScope::RequestBody,
        "$.user.custom.deviceName",
        PrivacyAction::RemoveField,
    );
    // 只匹配账号对齐后的值，验证隐私步骤看到的是最终身份
    let mut mask = rule(
        PrivacyScope::RequestBody,
        "$.user.userID",
        PrivacyAction::RegexReplace,
    );
    mask.steps[0].pattern = Some("^user-chatgpt-".to_owned());
    mask.steps[0].replacement = "masked-".to_owned();
    remove.steps.extend(mask.steps);
    execute_skydive(&provider, request(), attempt(remove))
        .await
        .expect("sanitize Statsig");
    let received = server.received_requests().await.expect("requests");
    assert_eq!(received.len(), 1);
    let sent = &received[0];
    let payload: Value = serde_json::from_slice(&sent.body).expect("JSON");
    assert_eq!(payload["user"]["custom"], json!({"keep":17}));
    assert_eq!(payload["user"]["userID"], format!("masked-{FIRST}"));
    assert_eq!(
        payload["user"]["customIDs"]["account_id"],
        format!("chatgpt-{FIRST}")
    );
    assert_eq!(sent.headers["x-skydive-client"], "ios-once");
    assert!(!sent.headers.contains_key("cookie"));
    let mut invalid = rule(
        PrivacyScope::RequestBody,
        "$.user.custom.deviceName",
        PrivacyAction::SetValue,
    );
    invalid.steps[0].value = json!(42);
    let error = execute_skydive(&provider, request(), attempt(invalid))
        .await
        .expect_err("privacy rejection");
    assert_eq!(
        error.send_state(),
        gateway_core::upstream::UpstreamSendState::NotSent
    );
    assert!(error.retry_is_prohibited());
    assert_eq!(server.received_requests().await.expect("requests").len(), 1);
}

#[tokio::test]
async fn skydive_companion_endpoints_align_statsig_identity_isolate_cookies_preserve_ua_and_keep_session_affinity()
 {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("pro")).await;
    seed_oauth_with_plan(&store, SECOND, Some("plus")).await;
    let chatgpt = MockServer::start().await;
    let statsig = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/backend-api/tbo/primary"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("set-cookie", "oai-did=chatgpt_cookie; Path=/; Max-Age=3600")
                .set_body_json(json!({"primary": "tbo_value", "unknown_flag": true})),
        )
        .mount(&chatgpt)
        .await;
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/usage"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"plan_type": "pro", "rate_limit": {"allowed": true}})),
        )
        .mount(&chatgpt)
        .await;
    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .mount(&chatgpt)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(ResponseTemplate::new(204))
        .mount(&chatgpt)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/initialize"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("set-cookie", "oai-did=statsig_cookie; Path=/; Max-Age=3600")
                .set_body_json(json!({"feature_gates": {"skydive_v2": {"value": true}}})),
        )
        .mount(&statsig)
        .await;

    let provider =
        super::contract::cookie_provider(&store, format!("{}/backend-api", chatgpt.uri()));
    let scope = scope_for_accounts(
        &[FIRST, SECOND],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );

    // KEY_A 先走 tbo/primary -> wham/usage -> ab/initialize -> realtime/sd，全程稳定命中同一账号且保留 Skydive UA
    let (tbo_acct, tbo_status, _, tbo_body) = execute_skydive(
        &provider,
        skydive_get_request(
            "skydive-tbo-primary",
            Some("client=ios"),
            &[
                ("user-agent", SKYDIVE_UA.as_bytes()),
                ("originator", b"spoofed_originator"),
                ("version", b"99.0.0"),
            ],
        ),
        attempt_for(KEY_A, scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("tbo/primary");
    assert_eq!(tbo_status, Some(200));
    assert_eq!(
        serde_json::from_slice::<Value>(&tbo_body).expect("tbo body json")["unknown_flag"],
        true
    );

    let (usage_acct, usage_status, _, usage_body) = execute_skydive(
        &provider,
        skydive_get_request(
            "skydive-wham-usage",
            None,
            &[("user-agent", SKYDIVE_UA.as_bytes())],
        ),
        attempt_for(KEY_A, scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("wham/usage");
    assert_eq!(usage_acct, tbo_acct);
    assert_eq!(usage_status, Some(200));
    assert_eq!(
        serde_json::from_slice::<Value>(&usage_body).expect("usage body json")["plan_type"],
        "pro"
    );

    let statsig_input = json!({
        "user": {
            "userID": "downstream-foreign-user",
            "email": "downstream@private.example",
            "ip": "203.0.113.9",
            "privateAttributes": {"secret": true},
            "customIDs": {
                "account_id": "downstream-foreign-account",
                "device_id": "ios-device-keep"
            },
            "appVersion": "26.1222.1002638",
            "systemName": "iOS"
        },
        "statsigMetadata": {"sdkType": "ios-client"},
        "hash": "djb2"
    });
    let (ab_acct, ab_status, _, ab_body) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-ab-initialize",
            None,
            &[
                ("user-agent", SKYDIVE_UA.as_bytes()),
                ("originator", b"spoofed_originator"),
                ("version", b"99.0.0"),
                ("x-openai-fedramp", b"true"),
                ("content-type", b"application/json"),
                ("statsig-api-key", b"client-statsig-public"),
                ("statsig-client-time", b"1798761600000"),
                ("x-openai-authorization", b"Bearer downstream-client-key"),
            ],
            Bytes::from(statsig_input.to_string()),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(Arc::new(StatsigLoopback {
                uri: statsig.uri(),
                rewrite: None,
            })),
        ),
    )
    .await
    .expect("ab/initialize");
    assert_eq!(ab_acct, tbo_acct);
    assert_eq!(ab_status, Some(200));
    assert_eq!(
        serde_json::from_slice::<Value>(&ab_body).expect("ab body json")["feature_gates"]["skydive_v2"]
            ["value"],
        true
    );

    let (sd_acct, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[("user-agent", SKYDIVE_UA.as_bytes())],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_A, scope.clone(), AccountAffinity::Preferred),
    )
    .await
    .expect("realtime/sd");
    assert_eq!(sd_acct, tbo_acct);

    // 验证 ab.chatgpt.com 收到的认证头、Skydive UA 保留、无 originator/version 及 user 身份对齐
    let statsig_reqs = statsig.received_requests().await.expect("statsig requests");
    assert_eq!(statsig_reqs.len(), 1);
    let ab_req = &statsig_reqs[0];
    assert_eq!(ab_req.url.path(), "/v1/initialize");
    assert_eq!(
        ab_req.headers["x-openai-authorization"],
        format!("Bearer at-{ab_acct}")
    );
    assert_eq!(ab_req.headers["user-agent"], SKYDIVE_UA);
    assert_eq!(ab_req.headers["statsig-api-key"], "client-statsig-public");
    assert_eq!(ab_req.headers["statsig-client-time"], "1798761600000");
    for forbidden in [
        "authorization",
        "cookie",
        "chatgpt-account-id",
        "originator",
        "version",
        "x-openai-fedramp",
    ] {
        assert!(
            !ab_req.headers.contains_key(forbidden),
            "Statsig request leaked {forbidden}"
        );
    }
    let rewritten: Value = serde_json::from_slice(&ab_req.body).expect("rewritten statsig json");
    assert_eq!(
        rewritten["user"]["userID"],
        format!("user-chatgpt-{ab_acct}")
    );
    assert_eq!(
        rewritten["user"]["customIDs"]["account_id"],
        format!("chatgpt-{ab_acct}")
    );
    assert_eq!(
        rewritten["user"]["customIDs"]["device_id"],
        "ios-device-keep"
    );
    assert_eq!(rewritten["user"]["appVersion"], "26.1222.1002638");
    assert_eq!(rewritten["statsigMetadata"]["sdkType"], "ios-client");
    assert!(rewritten["user"].get("email").is_none());
    assert!(rewritten["user"].get("ip").is_none());
    assert!(rewritten["user"].get("privateAttributes").is_none());

    // 确认 chatgpt.com 配套请求同样保留 Skydive UA、不注入 originator/version，且未混入 Statsig Set-Cookie
    let chatgpt_reqs = chatgpt.received_requests().await.expect("chatgpt requests");
    for req in &chatgpt_reqs {
        assert_eq!(req.headers["user-agent"], SKYDIVE_UA);
        assert!(!req.headers.contains_key("originator"));
        assert!(!req.headers.contains_key("version"));
    }
    for path in ["/backend-api/wham/usage", "/realtime/sd"] {
        let request = chatgpt_reqs
            .iter()
            .find(|req| req.url.path() == path)
            .expect("ChatGPT request");
        assert_eq!(request.headers["cookie"], "oai-did=chatgpt_cookie");
    }

    // KEY_A 正在占用 tbo_acct 通话时，KEY_B 的预检自动绑定到另一空闲账号
    let (key_b_preflight_acct, _, _, _) = execute_skydive(
        &provider,
        skydive_get_request("skydive-tbo-primary", None, &[]),
        attempt_for(KEY_B, scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("key_b preflight");
    assert_ne!(key_b_preflight_acct, tbo_acct);

    // 若单账号池已被 KEY_A 占用，KEY_C 的只读/预检仍可借号成功，但 realtime/sd 与 feedback/complete 均严格拒绝
    let single_busy_scope = scope_for_accounts(
        &[tbo_acct.as_str()],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let (borrowed_acct, borrowed_status, _, _) = execute_skydive(
        &provider,
        skydive_get_request("skydive-wham-usage", None, &[]),
        attempt_for(KEY_C, single_busy_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("borrowed wham/usage");
    assert_eq!(borrowed_acct, tbo_acct);
    assert_eq!(borrowed_status, Some(200));

    let still_busy = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_for(KEY_C, single_busy_scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect_err("realtime/sd busy");
    assert_eq!(
        still_busy.kind(),
        ProviderErrorKind::AccountCapacityUnavailable
    );

    let feedback_busy = execute_skydive(
        &provider,
        skydive_request(
            "skydive-feedback-complete",
            None,
            &[("content-type", b"application/json")],
            Bytes::from_static(b"{\"conversation_id\":\"foreign_conv\"}"),
        ),
        attempt_for(KEY_C, single_busy_scope, AccountAffinity::Strict),
    )
    .await
    .expect_err("feedback/complete busy");
    assert_eq!(
        feedback_busy.kind(),
        ProviderErrorKind::AccountCapacityUnavailable
    );
    assert_eq!(feedback_busy.retry_after(), Some(Duration::from_secs(15)));
    assert!(
        chatgpt
            .received_requests()
            .await
            .expect("chatgpt requests after foreign feedback")
            .iter()
            .all(
                |req| req.url.path() != "/backend-api/conversation/voice/skydive/feedback/complete"
            )
    );

    // 混合池场景：tbo_acct 健康且在 KEY_A 通话中，另一账号标记为 QuotaExhausted 时，
    // KEY_C 的只读/预检仍能临时借用健康的 tbo_acct 返回 200，而 realtime/sd 与 feedback/complete 仍返回 503 容量繁忙
    let exhausted_other = store
        .account(&key_b_preflight_acct)
        .expect("other account record");
    store
        .apply_quota_access(QuotaAccessChange {
            account_id: exhausted_other.id().clone(),
            expected_revision: exhausted_other.revision(),
            state: QuotaState::exhausted(QuotaEvidence::UsageLimitReached, SystemTime::now(), None),
        })
        .await
        .expect("exhaust second account in mixed pool");

    let (mixed_borrowed_acct, mixed_borrowed_status, _, _) = execute_skydive(
        &provider,
        skydive_get_request("skydive-wham-usage", None, &[]),
        attempt_for(KEY_C, scope.clone(), AccountAffinity::Strict),
    )
    .await
    .expect("mixed pool wham/usage borrows healthy occupied account");
    assert_eq!(mixed_borrowed_acct, tbo_acct);
    assert_eq!(mixed_borrowed_status, Some(200));

    for blocked_endpoint in ["skydive-realtime-sd", "skydive-feedback-complete"] {
        let mixed_busy = execute_skydive(
            &provider,
            skydive_request(
                blocked_endpoint,
                None,
                &[("content-type", b"application/json")],
                Bytes::from_static(b"{}"),
            ),
            attempt_for(KEY_C, scope.clone(), AccountAffinity::Strict),
        )
        .await
        .expect_err("mixed pool call and feedback must return busy");
        assert_eq!(
            mixed_busy.kind(),
            ProviderErrorKind::AccountCapacityUnavailable
        );
        assert_eq!(mixed_busy.retry_after(), Some(Duration::from_secs(15)));
    }
}

#[tokio::test]
async fn skydive_statsig_initialize_removes_user_id_when_account_lacks_upstream_user_id() {
    let store = Arc::new(MemoryAccountStore::default());
    let mut verified = profile("chatgpt-acct_no_user");
    verified.chatgpt_user_id = String::new();
    verified.plan_type = Some("plus".to_owned());
    store
        .seed_oauth_credential(ImportCodexOAuthCredential {
            account_id: "acct_no_user".to_owned(),
            name: "acct_no_user".to_owned(),
            secret: secret("at-acct_no_user"),
            verified_account: verified,
            next_refresh_at: Some(Utc::now() + chrono::Duration::minutes(30)),
            enabled: true,
        })
        .await;

    let chatgpt = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/backend-api/tbo/primary"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"primary": "healthy"})))
        .mount(&chatgpt)
        .await;
    let statsig = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/initialize"))
        .respond_with(|req: &wiremock::Request| {
            if req
                .headers
                .get("statsig-api-key")
                .and_then(|v| v.to_str().ok())
                == Some("bad-client-statsig-key")
            {
                ResponseTemplate::new(401)
                    .set_body_json(json!({"message": "Invalid Statsig SDK key"}))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({"feature_gates": {}}))
            }
        })
        .mount(&statsig)
        .await;

    let provider = provider_with_base_url(&store, format!("{}/backend-api", chatgpt.uri()));
    let scope = scope_for_accounts(
        &["acct_no_user"],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );

    let (_, status, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-ab-initialize",
            None,
            &[("content-type", b"application/json")],
            Bytes::from(
                json!({
                    "user": {
                        "userID": "downstream-foreign-user",
                        "customIDs": {"device_id": "keep-device"}
                    }
                })
                .to_string(),
            ),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(Arc::new(StatsigLoopback {
                uri: statsig.uri(),
                rewrite: None,
            })),
        ),
    )
    .await
    .expect("ab/initialize without upstream user id");
    assert_eq!(status, Some(200));

    let statsig_reqs = statsig.received_requests().await.expect("statsig requests");
    assert_eq!(statsig_reqs.len(), 1);
    let rewritten: Value =
        serde_json::from_slice(&statsig_reqs[0].body).expect("rewritten statsig body");
    assert!(
        rewritten["user"].get("userID").is_none(),
        "missing upstream_user_id must remove userID instead of substituting workspace account_id"
    );
    assert_eq!(
        rewritten["user"]["customIDs"]["account_id"],
        "chatgpt-acct_no_user"
    );
    assert_eq!(rewritten["user"]["customIDs"]["device_id"], "keep-device");

    // Statsig 域流元数据不得携带 credential_revision，确保全局 AccountErrorProtection 不会因第三方 Statsig 响应冻结或清零 ChatGPT OAuth 账号保护计数
    let ab_stream = Arc::clone(&provider)
        .execute(
            skydive_request(
                "skydive-ab-initialize",
                None,
                &[("content-type", b"application/json")],
                Bytes::from_static(b"{}"),
            ),
            attempt_with_middleware_and_rpm(
                KEY_A,
                scope.clone(),
                AccountAffinity::Preferred,
                0,
                Some(Arc::new(StatsigLoopback {
                    uri: statsig.uri(),
                    rewrite: None,
                })),
            ),
        )
        .await
        .expect("ab/initialize stream");
    assert!(
        ab_stream.metadata().credential_revision().is_none(),
        "Statsig initialize stream must omit credential_revision to bypass AccountErrorProtection"
    );
    drop(ab_stream);

    // 下游携带错误 statsig-api-key 导致 ab.chatgpt.com 返回 401 时，绝不能污染或禁用健康的 ChatGPT OAuth 账号
    let statsig_401 = execute_skydive(
        &provider,
        skydive_request(
            "skydive-ab-initialize",
            None,
            &[
                ("content-type", b"application/json"),
                ("statsig-api-key", b"bad-client-statsig-key"),
            ],
            Bytes::from_static(b"{}"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_B,
            scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(Arc::new(StatsigLoopback {
                uri: statsig.uri(),
                rewrite: None,
            })),
        ),
    )
    .await
    .expect_err("statsig 401 forwarded to caller");
    assert_eq!(statsig_401.upstream_status(), Some(401));

    let (healthy_acct, healthy_status, _, _) = execute_skydive(
        &provider,
        skydive_get_request("skydive-tbo-primary", None, &[]),
        attempt_for(KEY_A, scope, AccountAffinity::Preferred),
    )
    .await
    .expect("chatgpt OAuth account remains healthy after Statsig 401");
    assert_eq!(healthy_acct, "acct_no_user");
    assert_eq!(healthy_status, Some(200));
}

#[tokio::test]
async fn skydive_busy_pool_preflight_borrows_within_single_rpm_budget_without_pinning_affinity() {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("pro")).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let leases = Arc::new(TestLeaseCoordinator::default());
    leases.enable_rpm_enforcement();
    let chatgpt = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .mount(&chatgpt)
        .await;
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"plan_type": "pro"})))
        .mount(&chatgpt)
        .await;
    Mock::given(method("GET"))
        .and(path("/backend-api/tbo/primary"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"primary": "ok"})))
        .mount(&chatgpt)
        .await;

    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("{}/backend-api", chatgpt.uri()),
        Arc::clone(&leases),
    );
    let single_scope = scope_for_accounts(
        &[FIRST],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );

    // KEY_A 发起活跃通话（消耗本分钟唯一 RPM 名额），随后进入下一分钟 RPM 窗口但通话仍在进行
    execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        attempt_with_middleware_and_rpm(
            KEY_A,
            single_scope.clone(),
            AccountAffinity::Strict,
            1,
            None,
        ),
    )
    .await
    .expect("key_a call starts");
    assert_eq!(leases.requests.lock().expect("lease requests").len(), 1);
    leases.reset_rpm_window();

    // RPM 上限仅为 1 时，KEY_B 执行 wham/usage（即使经 Stage::Attempt 改写为新会话）：
    // 全池忙碌临时借号仅消费 1 次 RPM 且不写入亲和绑定，不会在 Stage::Attempt 后无谓重选双倍扣减 RPM
    let rewriter_busy_borrow: Arc<dyn MiddlewarePlan> = Arc::new(AttemptSessionRewriter {
        session_id: b"0195f3c0-0000-7000-8000-000000000301",
    });
    let (borrowed_acct, borrowed_status, _, _) = execute_skydive(
        &provider,
        skydive_get_request("skydive-wham-usage", None, &[]),
        attempt_with_middleware_and_rpm(
            KEY_B,
            single_scope,
            AccountAffinity::Strict,
            1,
            Some(rewriter_busy_borrow),
        ),
    )
    .await
    .expect("wham/usage succeeds within rpm_limit=1 without double lease consumption");
    assert_eq!(borrowed_acct, FIRST);
    assert_eq!(borrowed_status, Some(200));
    assert_eq!(
        leases.requests.lock().expect("lease requests").len(),
        2,
        "busy-pool preflight borrow must acquire a scheduling lease exactly once"
    );

    // 扩容加入空闲账号 SECOND 后，KEY_B 因未在借号时写死亲和，严格亲和下后续预检会自动落到空闲的 SECOND
    seed_oauth_with_plan(&store, SECOND, Some("plus")).await;
    leases.reset_rpm_window();
    let expanded_scope = scope_for_accounts(
        &[FIRST, SECOND],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let (next_acct, next_status, _, _) = execute_skydive(
        &provider,
        skydive_get_request("skydive-tbo-primary", None, &[]),
        attempt_with_middleware_and_rpm(
            KEY_B,
            expanded_scope.clone(),
            AccountAffinity::Strict,
            1,
            None,
        ),
    )
    .await
    .expect("key_b routes to newly added idle account");
    assert_eq!(next_acct, SECOND);
    assert_eq!(next_status, Some(200));

    // 同一 KEY_A 下无入站头的 wham/usage 被 Stage::Attempt 改写为新会话 S_2 时，自动从 FIRST 重定位到空闲的 SECOND
    leases.reset_rpm_window();
    let rewriter_preflight_s2: Arc<dyn MiddlewarePlan> = Arc::new(AttemptSessionRewriter {
        session_id: b"0195f3c0-0000-7000-8000-000000000302",
    });
    let (relocated_acct, relocated_status, _, _) = execute_skydive(
        &provider,
        skydive_get_request("skydive-wham-usage", None, &[]),
        attempt_with_middleware_and_rpm(
            KEY_A,
            expanded_scope,
            AccountAffinity::Preferred,
            2,
            Some(rewriter_preflight_s2),
        ),
    )
    .await
    .expect("attempt-rewritten wham/usage relocates away from occupied default-ingress account");
    assert_eq!(relocated_acct, SECOND);
    assert_eq!(relocated_status, Some(200));
}

#[tokio::test]
async fn skydive_companions_follow_active_call_over_preferred_primary_until_feedback() {
    let store = Arc::new(MemoryAccountStore::default());
    seed_oauth_with_plan(&store, FIRST, Some("pro")).await;
    seed_oauth_with_plan(&store, SECOND, Some("plus")).await;
    let affinity = Arc::new(MemorySessionAffinity::default());
    let leases = Arc::new(TestLeaseCoordinator::default());
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(ResponseTemplate::new(204))
        .mount(&upstream)
        .await;
    let statsig = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/initialize"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&statsig)
        .await;
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::clone(&affinity),
        format!("{}/backend-api", upstream.uri()),
        Arc::clone(&leases),
    );

    let session_id = b"0195f3c0-0000-7000-8000-000000000311" as &[u8];
    let direct = &[("session-id", session_id)][..];
    let other = &[(
        "session-id",
        b"0195f3c0-0000-7000-8000-000000000312" as &[u8],
    )][..];
    let scope = scope_for_accounts(
        &[FIRST, SECOND],
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let preferred = |rewrite: bool| {
        let middleware = Some(Arc::new(StatsigLoopback {
            uri: statsig.uri(),
            rewrite: rewrite.then_some(session_id),
        }) as Arc<dyn MiddlewarePlan>);
        attempt_with_middleware_and_rpm(
            KEY_A,
            scope.clone(),
            AccountAffinity::Preferred,
            0,
            middleware,
        )
    };
    let usage =
        |headers: &[(&str, &[u8])]| skydive_get_request("skydive-wham-usage", None, headers);
    // 让三种入站方式都先绑定 FIRST，只有默认入口在建连时登记为通话别名
    for headers in [direct, &[], other] {
        let (primary, _, _, _) = execute_skydive(
            &provider,
            usage(headers),
            attempt_for(
                KEY_A,
                scope_for_accounts(
                    &[FIRST],
                    GroupPermissions::default(),
                    AccountModelAccess::all(),
                ),
                AccountAffinity::Preferred,
            ),
        )
        .await
        .expect("bind preferred primary");
        assert_eq!(primary, FIRST);
    }
    let first = ProviderAccountId::new(FIRST).expect("first");
    leases
        .busy_accounts
        .lock()
        .expect("busy accounts")
        .insert(first.clone());
    let (owner, _, _, _) = execute_skydive(
        &provider,
        skydive_request(
            "skydive-realtime-sd",
            None,
            &[],
            Bytes::from_static(b"v=0\r\n"),
        ),
        preferred(true),
    )
    .await
    .expect("dial on idle account");
    assert_eq!(owner, SECOND);
    leases
        .busy_accounts
        .lock()
        .expect("busy accounts")
        .remove(&first);

    let feedback = || {
        skydive_request(
            "skydive-feedback-complete",
            None,
            direct,
            Bytes::from_static(b"{}"),
        )
    };
    let verify_companions = async || {
        // 直传、命中入站别名、改写后才解析出归属，均应优先使用通话账号
        let mut routed = Vec::new();
        for (headers, rewrite) in [(direct, false), (&[][..], true), (other, true)] {
            for request in [
                skydive_get_request("skydive-tbo-primary", None, headers),
                usage(headers),
                skydive_request(
                    "skydive-ab-initialize",
                    None,
                    headers,
                    Bytes::from_static(b"{}"),
                ),
            ] {
                let (account, _, _, _) = execute_skydive(&provider, request, preferred(rewrite))
                    .await
                    .expect("companion request");
                routed.push(account);
            }
        }
        assert_eq!(routed, [SECOND; 9]);
    };
    verify_companions().await;

    // 挂断标记登记后暂停消费，取消时必须撤销标记并保留原通话
    let context = preferred(false);
    let cancellation = context.cancellation().clone();
    let mut closing = Arc::clone(&provider)
        .execute(feedback(), context)
        .await
        .expect("prepare feedback");
    assert_eq!(closing.metadata().provider_account_id().as_str(), SECOND);
    verify_companions().await;
    cancellation.cancel();
    let mut failure = None;
    while let Some(event) = closing.next().await {
        if let Err(error) = event {
            failure = Some(error);
        }
    }
    assert_eq!(
        failure.expect("feedback cancelled").kind(),
        ProviderErrorKind::Cancelled
    );
    drop(closing);
    verify_companions().await;

    let requests = statsig.received_requests().await.expect("Statsig requests");
    assert_eq!(requests.len(), 9);
    for request in requests {
        assert_eq!(
            request.headers["x-openai-authorization"],
            format!("Bearer at-{SECOND}")
        );
        let body: Value = request.body_json().expect("Statsig body");
        assert_eq!(body["user"]["userID"], format!("user-chatgpt-{SECOND}"));
        assert_eq!(
            body["user"]["customIDs"]["account_id"],
            format!("chatgpt-{SECOND}")
        );
    }

    // 同一查询实际使用通话账号、临时借号、挂断后恢复普通亲和，两个插件阶段都要看到相同的判断
    let observed = Arc::new(AccountObservations::default());
    let query = async || {
        let context = attempt_with_middleware_and_rpm(
            KEY_A,
            scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(observed.clone()),
        );
        execute_skydive(&provider, usage(direct), context)
            .await
            .expect("observe account relation")
            .0
    };
    assert_eq!(query().await, SECOND);

    // 归属账号自身满载时允许查询回退，不能重复领取空闲账号租约或迁移通话
    let second = ProviderAccountId::new(SECOND).expect("second");
    leases
        .busy_accounts
        .lock()
        .expect("busy accounts")
        .insert(second.clone());
    assert_eq!(query().await, FIRST);
    for headers in [&[][..], other] {
        let before = leases.requests.lock().expect("lease requests").len();
        let (fallback, _, _, _) = execute_skydive(&provider, usage(headers), preferred(true))
            .await
            .expect("fall back when call owner is busy");
        assert_eq!(fallback, FIRST);
        let idle_leases = leases.requests.lock().expect("lease requests")[before..]
            .iter()
            .filter(|request| request.account_id() == &first)
            .count();
        assert_eq!(idle_leases, 1);
    }
    leases
        .busy_accounts
        .lock()
        .expect("busy accounts")
        .remove(&second);

    let (released, _, _, _) = execute_skydive(&provider, feedback(), preferred(false))
        .await
        .expect("release escaped call");
    assert_eq!(released, SECOND);
    assert_eq!(affinity.skydive_active_resource_count(), 0);
    assert_eq!(query().await, FIRST);
    use gateway_core::account::AccountRelation::{Different, Same};
    observed.assert_relations(&[Same, Different, Same]);
}

#[tokio::test]
async fn skydive_companions_and_feedback_resolve_owners_beyond_ingress_alias_capacity() {
    let store = Arc::new(MemoryAccountStore::default());
    let accounts = [
        "acct_01", "acct_02", "acct_03", "acct_04", "acct_05", "acct_06", "acct_07", "acct_08",
        "acct_09",
    ];
    for account in accounts {
        seed_oauth_with_plan(&store, account, Some("plus")).await;
    }
    let scope = scope_for_accounts(
        &accounts,
        GroupPermissions::default(),
        AccountModelAccess::all(),
    );
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/realtime/sd"))
        .respond_with(ResponseTemplate::new(201).set_body_raw("v=0\r\n", "application/sdp"))
        .expect(9)
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/backend-api/wham/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(10)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/backend-api/conversation/voice/skydive/feedback/complete",
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(9)
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/backend-api/tbo/primary"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&upstream)
        .await;
    let statsig = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/initialize"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&statsig)
        .await;
    let leases = Arc::new(TestLeaseCoordinator::default());
    let provider = provider_with_affinity_and_base_url_and_leases(
        &store,
        Arc::new(MemorySessionAffinity::default()),
        format!("{}/backend-api", upstream.uri()),
        Arc::clone(&leases),
    );
    let attempt = |session_id: &'static [u8]| {
        attempt_with_middleware_and_rpm(
            KEY_A,
            scope.clone(),
            AccountAffinity::Preferred,
            0,
            Some(Arc::new(AttemptSessionRewriter { session_id })),
        )
    };

    // 活跃入站提示溢出后，仍按中间件确认的生效会话定位各自的通话账号
    let mut calls = Vec::new();
    for session in [
        b"0195f3c0-0000-7000-8000-000000000501",
        b"0195f3c0-0000-7000-8000-000000000502",
        b"0195f3c0-0000-7000-8000-000000000503",
        b"0195f3c0-0000-7000-8000-000000000504",
        b"0195f3c0-0000-7000-8000-000000000505",
        b"0195f3c0-0000-7000-8000-000000000506",
        b"0195f3c0-0000-7000-8000-000000000507",
        b"0195f3c0-0000-7000-8000-000000000508",
        b"0195f3c0-0000-7000-8000-000000000509",
    ] {
        let (owner, _, _, _) = execute_skydive(
            &provider,
            skydive_request(
                "skydive-realtime-sd",
                None,
                &[],
                Bytes::from_static(b"v=0\r\n"),
            ),
            attempt(session),
        )
        .await
        .expect("dial distinct effective session");
        calls.push((session, owner));
    }
    assert_eq!(
        calls
            .iter()
            .map(|(_, owner)| owner)
            .collect::<BTreeSet<_>>()
            .len(),
        accounts.len()
    );
    // 提示已不完整，严格排队也不能让第二路的配套请求等待第一路的繁忙账号
    let first = ProviderAccountId::new(calls[0].1.clone()).expect("first account");
    leases
        .busy_accounts
        .lock()
        .expect("busy")
        .insert(first.clone());
    for request in [
        skydive_get_request("skydive-tbo-primary", None, &[]),
        skydive_get_request("skydive-wham-usage", None, &[]),
        skydive_request(
            "skydive-ab-initialize",
            None,
            &[],
            Bytes::from_static(b"{}"),
        ),
    ] {
        let attempt = queued_skydive_attempt(
            KEY_A,
            scope.clone(),
            Some(Arc::new(StatsigLoopback {
                uri: statsig.uri(),
                rewrite: Some(calls[1].0),
            })),
        );
        let (account, _, _, _) = execute_skydive(&provider, request, attempt)
            .await
            .expect("follow T2 without waiting for T1");
        assert_eq!(account, calls[1].1);
    }
    leases.busy_accounts.lock().expect("busy").remove(&first);

    // 先结束中间七路。第九路账号满载也不能影响第一路的用量查询和挂断
    let busy = ProviderAccountId::new(calls[8].1.clone()).expect("ninth account");
    leases
        .busy_accounts
        .lock()
        .expect("busy")
        .insert(busy.clone());
    calls[..8].rotate_left(1);
    for (session, owner) in calls {
        if owner == busy.as_str() {
            leases.busy_accounts.lock().expect("busy").remove(&busy);
        }
        for request in [
            skydive_get_request("skydive-wham-usage", None, &[]),
            skydive_request(
                "skydive-feedback-complete",
                None,
                &[],
                Bytes::from_static(b"{}"),
            ),
        ] {
            let (account, _, _, _) = execute_skydive(&provider, request, attempt(session))
                .await
                .expect("follow effective owner");
            assert_eq!(account, owner);
        }
    }
}
