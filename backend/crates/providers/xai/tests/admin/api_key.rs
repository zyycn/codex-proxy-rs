//! 验证 API Key 管理闭环及真实 HTTP 目录和原生 Responses 链路

use super::*;
use futures::StreamExt;
use gateway_admin::model::provider_credentials::PreparedCredentialCreate;
use gateway_core::account::{CredentialState, NewProviderAccount, PlaintextCredential, QuotaState};
use gateway_core::engine::provider::ProviderRequest;
use gateway_core::engine::{AccountAttemptContext, AttemptContext, ModelRequestId};
use gateway_core::operation::{Feature, GenerateRequest, OperationKind, ProtocolPayload};
use gateway_core::routing::{
    ClientRoutingScope, ConfigRevision, FrozenAccountScope, ModelCapabilities, ProviderModel,
    PublicModelId, RoutingContext, RuntimeAccount, RuntimeAccountDirectory, RuntimeSnapshot,
    SupportLevel,
};
use std::collections::BTreeSet;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

const KEY: &str = "synthetic-api-key-private";
const MODEL: &str = "grok-relay-model";

fn document(value: Value) -> ProviderDocument {
    ProviderDocument::new(OpaqueProviderData::new(value.as_object().unwrap().clone()))
}

async fn import(
    bundle: &gateway_admin::ports::provider::ProviderBundle,
    base: &str,
) -> PreparedCredentialCreate {
    bundle.admin.prepare_import(PrepareCredentialImport { default_outbound_proxy: None,
        document: document(json!({"authentication_kind":"api_key", "base_url":base, "api_key":KEY, "name":"API relay"}))
    }).await.unwrap().credentials.remove(0)
}

async fn seed(
    store: &MemoryProviderAccountStore,
    prepared: PreparedCredentialCreate,
) -> ProviderAccount {
    assert!(!prepared.has_refresh_token);
    assert!(prepared.access_token_expires_at.is_none());
    let account = ProviderAccount::new(
        prepared.account_id,
        prepared.provider_kind,
        prepared.name,
        None,
        prepared.authentication_kind,
        CredentialRevision::new(1).unwrap(),
        None,
    )
    .with_outbound_proxy(prepared.outbound_proxy)
    .with_model_access(prepared.model_access.unwrap_or_default())
    .with_account_facts(
        true,
        CredentialState::Ready,
        QuotaState::unknown(),
        None,
        None,
    );
    store
        .create_account(NewProviderAccount {
            account: account.clone(),
            model_access: None,
            credential: PlaintextCredential::new(
                prepared.provider_material.into_provider_data().into_inner(),
            ),
        })
        .await
        .unwrap();
    account
}

async fn fixture() -> (
    Arc<MemoryProviderAccountStore>,
    gateway_admin::ports::provider::ProviderBundle,
) {
    let store = MemoryProviderAccountStore::shared();
    let bundle = provider_xai::initialize(
        provider_ports_with(store.clone(), Arc::new(TestOAuthPending::default())),
        Default::default(),
    )
    .await
    .unwrap();
    (store, bundle)
}

#[tokio::test]
async fn api_key_import_configuration_rotation_and_export() {
    let (store, bundle) = fixture().await;
    let unnamed = bundle.admin.prepare_import(PrepareCredentialImport { default_outbound_proxy: None,
        document: document(json!({"authentication_kind":"api_key", "base_url":"https://api.x.ai/v1", "api_key":KEY}))
    }).await.unwrap();
    assert_eq!(unnamed.credentials[0].name, "密钥账号");
    let prepared = import(&bundle, "https://api.x.ai/v1/").await;
    assert!(!format!("{prepared:?}").contains(KEY));
    let account = seed(&store, prepared).await;
    assert!(bundle.admin.is_direct_account("api_key"));
    let configuration = bundle
        .admin
        .account_configuration(account.id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        configuration.expose_to_provider().expose_to_provider(),
        json!({"base_url":"https://api.x.ai/v1"})
            .as_object()
            .unwrap()
    );
    let record = account_record(&account);
    let refreshed = bundle
        .admin
        .prepare_refresh(PrepareCredentialRefresh {
            account: record.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(refreshed.kind(), ProviderAdminErrorKind::Unsupported);
    let quota = bundle
        .admin
        .quota(ProviderQuotaRequest {
            account_id: account.id().clone(),
            refresh: false,
            rolling_usage: None,
        })
        .await
        .unwrap();
    assert!(quota.windows.is_empty());
    let quota = bundle
        .admin
        .quota(ProviderQuotaRequest {
            account_id: account.id().clone(),
            refresh: true,
            rolling_usage: None,
        })
        .await
        .unwrap_err();
    assert_eq!(quota.kind(), ProviderAdminErrorKind::Unsupported);
    for replacement in [None, Some("replacement-key")] {
        let mut update = json!({"base_url":"https://relay.example/native/v1"});
        if let Some(key) = replacement {
            update["api_key"] = json!(key);
        }
        let rotation = bundle
            .admin
            .prepare_rotation(PrepareCredentialRotation {
                account: record.clone(),
                provider_material: document(update),
            })
            .await
            .unwrap();
        let material = rotation
            .facts()
            .provider_material
            .expose_to_provider()
            .expose_to_provider();
        assert_eq!(material["api_key"], replacement.unwrap_or(KEY));
        assert_eq!(material["base_url"], "https://relay.example/native/v1");
        assert!(!rotation.facts().has_refresh_token);
        assert!(!rotation.facts().preserve_credential_state);
    }
    let unchanged = bundle
        .admin
        .prepare_rotation(PrepareCredentialRotation {
            account: record.clone(),
            provider_material: document(json!({"base_url":"https://api.x.ai/v1/"})),
        })
        .await
        .unwrap();
    assert!(unchanged.facts().preserve_credential_state);
    let loaded = store
        .load_credential(account.id(), account.revision())
        .await
        .unwrap();
    let exported = bundle
        .admin
        .export_credentials(vec![ProviderExportCredentialInput {
            account: record,
            provider_material: ProviderDocument::new(OpaqueProviderData::new(
                loaded.credential.into_inner(),
            )),
        }])
        .await
        .unwrap();
    let canonical = Value::Object(
        exported
            .document
            .expose_to_provider()
            .expose_to_provider()
            .clone(),
    );
    assert_eq!(canonical["accounts"][0]["credentials"]["apiKey"], KEY);
    for (field, wrong) in [
        ("/credentials/schemaVersion", json!(99)),
        ("/authenticationKind", json!("oauth")),
        ("/connection/baseUrl", json!("ftp://invalid.example")),
    ] {
        let mut invalid = canonical.clone();
        *invalid["accounts"][0].pointer_mut(field).unwrap() = wrong;
        assert_eq!(
            bundle
                .admin
                .prepare_import(PrepareCredentialImport {
                    default_outbound_proxy: None,
                    document: document(invalid)
                })
                .await
                .unwrap_err()
                .kind(),
            ProviderAdminErrorKind::Invalid
        );
    }
    let imported = bundle
        .admin
        .prepare_import(PrepareCredentialImport {
            default_outbound_proxy: None,
            document: exported.document,
        })
        .await
        .unwrap();
    assert_eq!(imported.credentials.len(), 1);
    let material = imported.credentials[0]
        .provider_material
        .expose_to_provider()
        .expose_to_provider();
    assert_eq!(material["api_key"], KEY);
    assert_eq!(material["base_url"], "https://api.x.ai/v1");
}

#[tokio::test]
async fn api_key_rejects_secret_urls_invalid_headers_and_unknown_fields() {
    let (_, bundle) = fixture().await;
    for (field, invalid) in [
        ("base_url", "https://user:password@relay.example/v1"),
        ("base_url", "https://relay.example/v1?api_key=private"),
        ("base_url", "ftp://relay.example/v1"),
        ("api_key", "bad\r\nheader"),
        ("refresh_token", "wrong-auth"),
        ("unknown_field", "unexpected"),
    ] {
        let mut value = json!({
            "authentication_kind":"api_key", "base_url":"https://relay.example/v1", "api_key":KEY
        });
        value[field] = json!(invalid);
        let error = bundle
            .admin
            .prepare_import(PrepareCredentialImport {
                default_outbound_proxy: None,
                document: document(value),
            })
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ProviderAdminErrorKind::Invalid, "{field}");
        assert!(!format!("{error:?}").contains(KEY));
    }
}

#[tokio::test]
async fn api_key_catalog_uses_configured_prefix_and_account_revision_scope() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/custom/v1/models"))
        .and(header("authorization", format!("Bearer {KEY}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"object":"list", "data":[{"id":"relay/grok"}]})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let (store, bundle) = fixture().await;
    let account = seed(
        &store,
        import(&bundle, &format!("{}/custom/v1/", server.uri())).await,
    )
    .await;
    let models = bundle.admin.models(account.id(), true).await.unwrap();
    assert_eq!(models.models[0].id.as_str(), "relay/grok");
    store.set_outbound_allowed(account.id(), false);
    assert!(bundle.admin.models(account.id(), true).await.is_err());
    assert_eq!(
        bundle
            .admin
            .models(account.id(), false)
            .await
            .unwrap()
            .models
            .len(),
        1
    );
    let other = seed(
        &store,
        import(&bundle, &format!("{}/other/v1", server.uri())).await,
    )
    .await;
    let scope = provider_xai::GrokCatalogScope::for_account(&account).unwrap();
    assert_ne!(
        scope,
        provider_xai::GrokCatalogScope::for_account(&other).unwrap()
    );
    let bumped = ProviderAccount::new(
        account.id().clone(),
        account.provider().clone(),
        "updated".into(),
        None,
        "api_key".into(),
        CredentialRevision::new(2).unwrap(),
        None,
    );
    assert_ne!(
        scope,
        provider_xai::GrokCatalogScope::for_account(&bumped).unwrap()
    );
    let requests = server.received_requests().await.unwrap();
    assert!(!requests[0].headers.contains_key("x-userid"));
    assert!(!requests[0].headers.contains_key("x-xai-token-auth"));
}

#[tokio::test]
async fn api_key_and_oauth_catalogs_share_models_without_inheriting_unknown_capabilities() {
    struct Catalog;
    impl provider_xai::GrokModelCatalogTransport for Catalog {
        fn execute(
            &self,
            request: provider_xai::GrokModelCatalogRequest,
        ) -> provider_xai::GrokModelCatalogTransportFuture<'_> {
            let body = if request
                .headers()
                .iter()
                .any(|header| header.name() == "x-userid")
            {
                json!({"object":"list", "data":[{"model":MODEL,"name":"OAuth model", "api_backend":"responses", "supported_in_api":true,
                    "context_window":131072,"stream_tool_calls":true,"reasoning_efforts":[{"value":"high","default":true}]}]})
            } else {
                json!({"object":"list", "data":[{"id":MODEL}]})
            };
            Box::pin(async move {
                Ok(provider_xai::GrokModelCatalogTransportResponse::new(
                    serde_json::to_vec(&body).unwrap(),
                    None,
                ))
            })
        }
    }
    let (store, bundle) = fixture().await;
    let account = seed(&store, import(&bundle, "https://relay.example/v1").await).await;
    let oauth = create_input("mixed_catalog", "mixed-catalog-subject");
    seed_input(&store, &oauth).await.unwrap();
    let service = crate::support::grok_catalog_service(
        GrokCredentialRepository::new(store),
        Arc::new(Catalog),
        MemoryGrokCatalogCache::shared(),
    );
    let models = service.query_models().await.unwrap();
    assert_eq!(models.len(), 1);
    let (model, sources) = &models[0];
    assert!(sources.contains(account.id()) && sources.contains(&oauth.account_id));
    assert_eq!(
        model.capabilities().responses_api(),
        provider_xai::GrokCatalogCapabilityEvidence::DeclaredNative
    );
    assert_eq!(
        model.capabilities().reasoning_effort(),
        provider_xai::GrokCatalogCapabilityEvidence::Unknown
    );
    assert!(model.capabilities().reasoning_efforts().is_empty());
    assert!(model.limits().context_window_tokens().is_none());
}

#[tokio::test]
async fn api_key_fixed_diagnostic_and_cancelled_requests_keep_local_state() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(403)
                .set_body_json(json!({"error":{"code":"permission_denied","message":"Denied"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let (store, bundle) = fixture().await;
    let account = seed(
        &store,
        import(&bundle, &format!("{}/v1", server.uri())).await,
    )
    .await;
    let (cancelled, context) = request(&account, json!({"model":MODEL,"input":"cancelled"}));
    let cancellation = context.cancellation().clone();
    let mut stream = bundle
        .core
        .clone()
        .execute(cancelled, context)
        .await
        .unwrap();
    cancellation.cancel();
    assert_eq!(
        stream.next().await.unwrap().unwrap_err().kind(),
        gateway_core::error::ProviderErrorKind::Cancelled
    );
    drop(stream);
    assert!(server.received_requests().await.unwrap().is_empty());
    store.set_enabled(account.id(), false).await.unwrap();
    let (request, _) = request(&account, json!({"model":MODEL,"input":"diagnostic"}));
    let context = AttemptContext::new(
        gateway_core::engine::RequestAttemptContext::new(
            ModelRequestId::new("req_api_key_probe").unwrap(),
            ClientApiKeyId::new("key_api_key_client").unwrap(),
        ),
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(5),
        gateway_core::account::AccountSelectionPolicy::new(
            gateway_core::account::RotationStrategy::Smart,
            NonZeroU32::new(2).unwrap(),
        ),
        AccountAttemptContext::diagnostic(
            BTreeSet::new(),
            gateway_core::engine::probe::AccountProbeTarget::ConnectionTest(account.id().clone()),
            None,
        ),
        None,
        CancellationToken::new(),
    );
    let stream = bundle.core.clone().execute(request, context).await.unwrap();
    let failure = stream
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .find_map(Result::err)
        .unwrap();
    assert_eq!(failure.upstream_status(), Some(403));
    let account = store.account(account.id()).unwrap();
    assert!(!account.enabled());
    assert_eq!(account.credential_state(), CredentialState::Ready);
}

fn request(account: &ProviderAccount, body: Value) -> (ProviderRequest, AttemptContext) {
    let operation = Operation::Generate(GenerateRequest::from_protocol_payload(
        ProtocolPayload::json_object("openai", body.as_object().unwrap().clone()).unwrap(),
    ));
    let provider = account.provider().clone();
    let model = ProviderModel::new(
        provider.clone(),
        UpstreamModelId::new(MODEL).unwrap(),
        ModelCapabilities::new(BTreeSet::from([OperationKind::Generate]), None)
            .with_feature(Feature::NativeContinuation, SupportLevel::Native),
    );
    let scope = Arc::new(FrozenAccountScope::new(
        Arc::new(RuntimeAccountDirectory::new(BTreeMap::from([(
            account.id().clone(),
            RuntimeAccount::new(provider.clone(), BTreeSet::new()),
        )]))),
        ClientRoutingScope::all_accounts(),
    ));
    let snapshot = RuntimeSnapshot::new(
        ConfigRevision::new(1).unwrap(),
        gateway_core::settings::SettingsValues::new(2, "smart", Default::default(), None, None),
        vec![provider],
        vec![model],
        vec![],
    )
    .unwrap();
    let plan = snapshot
        .plan(
            &PublicModelId::new(MODEL).unwrap(),
            &operation,
            scope,
            &RoutingContext::default(),
        )
        .unwrap();
    let context = AttemptContext::new(
        gateway_core::engine::RequestAttemptContext::new(
            ModelRequestId::new("req_api_key_test").unwrap(),
            ClientApiKeyId::new("key_api_key_client").unwrap(),
        ),
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(5),
        gateway_core::account::AccountSelectionPolicy::new(
            gateway_core::account::RotationStrategy::Smart,
            NonZeroU32::new(2).unwrap(),
        ),
        AccountAttemptContext::new(BTreeSet::new(), Some(account.id().clone()), None),
        None,
        CancellationToken::new(),
    );
    (
        ProviderRequest::new(operation, plan.candidates()[0].clone()),
        context,
    )
}

#[tokio::test]
async fn api_key_native_responses_reuses_stream_and_reports_invalid_key_without_refresh() {
    let server = MockServer::start().await;
    let completed = json!({"type":"response.completed", "response":{"id":"resp_api", "model":MODEL, "status":"completed", "output":[{"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"hello"}]}], "usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}});
    let created = json!({"type":"response.created", "response":{"id":"resp_api", "model":MODEL}});
    let delta = json!({"type":"response.output_text.delta", "output_index":0, "content_index":0, "delta":"hello"});
    Mock::given(method("POST")).and(path("/custom/v1/responses")).and(header("authorization", format!("Bearer {KEY}")))
        .respond_with(ResponseTemplate::new(200).insert_header("content-type","text/event-stream")
            .set_body_string(format!("event: response.created\ndata: {created}\n\ndata: {delta}\n\nevent: response.completed\ndata: {completed}\n\ndata: [DONE]\n\n: closed\n\n"))).expect(2).mount(&server).await;
    let (store, bundle) = fixture().await;
    let account = seed(
        &store,
        import(&bundle, &format!("{}/custom/v1", server.uri())).await,
    )
    .await;
    seed_input(&store, &create_input("mixed_oauth", "mixed-oauth-subject"))
        .await
        .unwrap();
    for stream in [false, true] {
        let (request, context) = request(
            &account,
            json!({"model":MODEL,"input":"hello", "stream":stream}),
        );
        let mut result = bundle.core.clone().execute(request, context).await.unwrap();
        let mut completed = false;
        let mut received_text = false;
        while let Some(event) = result.next().await {
            assert!(!completed, "the terminal event must be followed by EOF");
            let event = event.unwrap();
            received_text |= event.wire_event().is_some_and(|wire| wire.data() == &delta);
            completed = event
                .canonical_facts()
                .iter()
                .any(|fact| matches!(fact, gateway_core::event::GatewayEvent::Completed(_)));
        }
        assert!(completed && received_text);
    }
    let (blocked, context) = request(&account, json!({"model":MODEL, "input":"blocked"}));
    let mut stream = bundle.core.clone().execute(blocked, context).await.unwrap();
    store.set_outbound_allowed(account.id(), false);
    let failure = stream.next().await.unwrap().unwrap_err();
    assert_eq!(
        failure.kind(),
        gateway_core::error::ProviderErrorKind::NoEligibleAccount
    );
    assert_eq!(
        failure.send_state(),
        gateway_core::upstream::UpstreamSendState::NotSent
    );
    drop(stream);
    store.set_outbound_allowed(account.id(), true);
    for sent in server.received_requests().await.unwrap() {
        assert!(!sent.headers.contains_key("x-grok-user-id"));
        assert!(!sent.headers.contains_key("x-xai-token-auth"));
        let body: Value = serde_json::from_slice(&sent.body).unwrap();
        assert_eq!(body["input"], "hello");
        assert_eq!(body["model"], MODEL);
    }
    server.reset().await;
    Mock::given(method("POST"))
        .and(path("/custom/v1/responses"))
        .respond_with(ResponseTemplate::new(401).set_body_json(
            json!({"error":{"code":"invalid_api_key","message":format!("Invalid key: {KEY}")}}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let (request, context) = request(&account, json!({"model":MODEL,"input":"hello"}));
    let result = bundle.core.clone().execute(request, context).await.unwrap();
    let error = result
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .find_map(Result::err)
        .expect("rejected API key");
    assert!(!error.requires_credential_recovery());
    assert!(!format!("{error:?}").contains(KEY));
    assert!(
        !error
            .client_visible_upstream_error()
            .unwrap()
            .message()
            .contains(KEY)
    );
    assert_eq!(
        store.account(account.id()).unwrap().credential_state(),
        CredentialState::Invalid
    );
}
