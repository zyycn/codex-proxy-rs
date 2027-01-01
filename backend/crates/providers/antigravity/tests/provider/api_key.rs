//! 真实 Provider 的 API Key 目录、原生转发、状态隔离和取消合同

use crate::credential::catalog::CatalogQuery;
use crate::support::{Fixture, context, request};
use futures::{StreamExt, TryStreamExt};
use gateway_core::{
    account::{CredentialRevision, CredentialState, ProviderAccount},
    engine::provider::{Provider, ProviderRequest},
    error::ProviderErrorKind,
    event::GatewayEvent,
    lifecycle::CancellationToken,
    operation::{GenerateRequest, Operation, ProtocolPayload, RawJsonPayload, TokenCountRequest},
};
use serde_json::{Value, json};
use std::{sync::atomic::Ordering, time::Duration};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path, query_param},
};

fn native_request(stream: bool, body: &[u8]) -> ProviderRequest {
    let payload = ProtocolPayload::from_json_bytes("genai", body.to_vec().into())
        .unwrap()
        .with_context(json!({"stream":stream}).as_object().unwrap().clone());
    ProviderRequest::new(
        Operation::Generate(GenerateRequest::from_protocol_payload(payload)),
        request(stream).candidate().clone(),
    )
}

fn count_request(body: Value) -> ProviderRequest {
    ProviderRequest::new(
        Operation::CountTokens(TokenCountRequest::from_raw_json(
            RawJsonPayload::new("genai", serde_json::to_vec(&body).unwrap().into()).unwrap(),
        )),
        request(false).candidate().clone(),
    )
}

#[tokio::test]
async fn json_and_sse_keep_native_bodies_signatures_and_usage() {
    for streaming in [false, true] {
        let upstream = MockServer::start().await;
        let action = if streaming {
            "streamGenerateContent"
        } else {
            "generateContent"
        };
        let response = r#"{"responseId":"native","candidates":[{"content":{"parts":[{"functionCall":{"name":"tool","args":{"x":1}},"thoughtSignature":"opaque-response"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":2},"unknown":12345678901234567890}"#;
        let template = if streaming {
            ResponseTemplate::new(200).set_body_raw(
                format!("id: event-1\nretry: 1000\ndata: {response}\n\n"),
                "text/event-stream",
            )
        } else {
            ResponseTemplate::new(200).set_body_raw(response, "application/json")
        };
        Mock::given(method("POST"))
            .and(path(format!("/relay/v1beta/models/fixture-model:{action}")))
            .and(header("x-goog-api-key", "fixture-key"))
            .respond_with(template)
            .expect(1)
            .mount(&upstream)
            .await;
        let fixture = Fixture::new(&upstream.uri());
        fixture
            .store
            .use_api_key(&format!("{}/relay/v1beta/", upstream.uri()));
        let body = br#"{ "contents":[{"role":"model","parts":[{"functionCall":{"name":"tool","args":{}},"thoughtSignature":"opaque-request"}]}],"systemInstruction":{"parts":[{"text":"caller instructions"}]},"unknown":12345678901234567890 }"#;
        let stream = fixture
            .provider
            .clone()
            .execute(
                native_request(streaming, body),
                context(super::execution::frozen_profile(), CancellationToken::new()),
            )
            .await
            .unwrap();
        assert!(upstream.received_requests().await.unwrap().is_empty());
        let events = stream.try_collect::<Vec<_>>().await.unwrap();
        let wire = events.iter().find_map(|event| event.wire_event()).unwrap();
        if streaming {
            assert_eq!(
                wire.data()["candidates"][0]["content"]["parts"][0]["thoughtSignature"],
                "opaque-response"
            );
        } else {
            assert_eq!(wire.raw_json_body().unwrap().as_ref(), response.as_bytes());
        }
        assert!(events.iter().flat_map(|event| event.canonical_facts()).any(
            |event| matches!(event, GatewayEvent::Usage(usage) if usage.input_tokens == Some(4))
        ));
        let requests = upstream.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].body, body);
        assert_eq!(requests[0].url.query(), streaming.then_some("alt=sse"));
        for name in [
            "authorization",
            "user-agent",
            "x-goog-user-project",
            "x-goog-api-client",
        ] {
            assert!(!requests[0].headers.contains_key(name));
        }
        assert_eq!(fixture.store.active_leases(), 0);
    }
}

#[tokio::test]
async fn account_blocked_after_selection_cannot_start_a_lazy_genai_stream() {
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    fixture
        .store
        .use_api_key(&format!("{}/v1beta", upstream.uri()));
    let mut stream = fixture
        .provider
        .clone()
        .execute(
            request(true),
            context(super::execution::frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap();
    *fixture.store.blocked_account.lock().unwrap() = stream.metadata().account_id().cloned();
    let error = stream.try_next().await.unwrap_err();
    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    assert_eq!(
        error.send_state(),
        gateway_core::upstream::UpstreamSendState::NotSent
    );
    assert!(stream.try_next().await.unwrap().is_none());
    drop(stream);
    assert!(upstream.received_requests().await.unwrap().is_empty());
    assert_eq!(fixture.store.active_leases(), 0);
}

#[tokio::test]
async fn native_count_keeps_generate_content_envelope_without_oauth_prompt() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1beta/models/fixture-model:countTokens"))
        .and(header("x-goog-api-key", "fixture-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"totalTokens":42})))
        .expect(1)
        .mount(&upstream)
        .await;
    let fixture = Fixture::new(&upstream.uri());
    fixture
        .store
        .use_api_key(&format!("{}/v1beta", upstream.uri()));
    let body = json!({"generateContentRequest":{"model":"models/public-alias","contents":[{"parts":[{"text":"hello"}]}],"systemInstruction":{"parts":[{"text":"caller"}]},"tools":[],"toolConfig":{}}});
    let events = fixture
        .provider
        .clone()
        .execute(
            count_request(body.clone()),
            context(super::execution::frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let mut expected = body;
    expected["generateContentRequest"]["model"] = json!("models/fixture-model");
    assert_eq!(
        upstream.received_requests().await.unwrap()[0]
            .body_json::<Value>()
            .unwrap(),
        expected
    );
    assert!(
        events
            .iter()
            .flat_map(|event| event.canonical_facts())
            .all(|event| !matches!(
                event,
                GatewayEvent::Usage(_) | GatewayEvent::CalculatedCost(_)
            ))
    );
    assert_eq!(fixture.store.active_leases(), 0);
}

#[tokio::test]
async fn model_pages_preserve_native_metadata_and_filter_operation_support() {
    use gateway_core::{
        routing::{ConfigRevision, ProviderModel, PublicModelId, RuntimeSnapshot},
        settings::SettingsValues,
    };
    let upstream = MockServer::start().await;
    Mock::given(method("GET")).and(path("/antigravity/v1beta/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models":[
            {"name":"models/fixture-model","displayName":"Native","outputTokenLimit":8192,"supportedGenerationMethods":["generateContent"],"custom":{"keep":true}},
            {"name":"models/embedding","supportedGenerationMethods":["embedContent"]}
        ],"nextPageToken":"page-two"}))).expect(1).mount(&upstream).await;
    Mock::given(method("GET")).and(path("/antigravity/v1beta/models")).and(query_param("pageToken","page-two"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models":[{"name":"models/count-only","supportedGenerationMethods":["countTokens"]}]})))
        .expect(1).with_priority(1).mount(&upstream).await;
    let fixture = Fixture::with_two_accounts(&upstream.uri());
    fixture
        .store
        .use_api_key(&format!("{}/antigravity/v1beta", upstream.uri()));
    let id = fixture
        .store
        .primary()
        .loaded
        .lock()
        .unwrap()
        .account
        .id()
        .clone();
    fixture
        .store
        .background_refresh
        .store(false, std::sync::atomic::Ordering::SeqCst);
    *fixture.store.primary().catalog.lock().unwrap() = None;
    fixture
        .catalog
        .reconcile(&gateway_core::lifecycle::CancellationToken::new())
        .await
        .unwrap();
    let models = fixture
        .catalog
        .account_models(&id, CatalogQuery::Read)
        .await
        .unwrap();
    assert_eq!(models.models.len(), 2);
    let catalog = fixture
        .catalog
        .client_model_catalog(&fixture.store.account_scope())
        .await
        .unwrap();
    let native = catalog
        .into_iter()
        .find(|entry| entry.model.as_str() == "fixture-model")
        .unwrap();
    let gateway_core::routing::ProviderModelContent::Native(payload) = native.content else {
        panic!("native model")
    };
    let value: Value = serde_json::from_slice(payload.body()).unwrap();
    assert_eq!(value["custom"], json!({"keep":true}));
    assert_eq!(value["outputTokenLimit"], 8192);
    let model = PublicModelId::new("fixture-model").unwrap();
    let generate = request(false);
    let count = count_request(json!({"contents":[]}));
    let kind = generate.candidate().provider();
    let snapshot = RuntimeSnapshot::new(
        ConfigRevision::new(1).unwrap(),
        SettingsValues::new(1, "smart", Default::default(), None, None),
        vec![kind.clone()],
        fixture
            .provider
            .query_model_capabilities()
            .await
            .unwrap()
            .into_iter()
            .map(|entry| {
                ProviderModel::new(
                    kind.clone(),
                    entry.upstream_model().clone(),
                    entry.capabilities().clone(),
                )
            })
            .collect(),
        vec![],
    )
    .unwrap();
    // API Key 的目录只声明生成，AICode OAuth 也不提供计数能力
    for (scope, can_count) in [
        (generate.candidate().account_scope().clone(), false),
        (fixture.store.account_scope(), false),
    ] {
        assert!(
            snapshot
                .public_models_for_operation(&scope, generate.operation())
                .contains(&model)
        );
        assert_eq!(
            snapshot
                .public_models_for_operation(&scope, count.operation())
                .contains(&model),
            can_count
        );
    }
    let error = fixture
        .provider
        .clone()
        .execute(
            count,
            context(super::execution::frozen_profile(), CancellationToken::new()),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), ProviderErrorKind::NoEligibleAccount);
    let requests = upstream.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| request.headers.get("x-goog-api-key").unwrap() == "fixture-key")
    );
}

#[tokio::test]
async fn stale_catalog_cannot_admit_replaced_credentials() {
    let fixture = Fixture::new("http://127.0.0.1:1");
    fixture.store.use_api_key("http://127.0.0.1:1/v1beta");
    {
        let mut loaded = fixture.store.primary().loaded.lock().unwrap();
        loaded.account = ProviderAccount::new(
            loaded.account.id().clone(),
            loaded.account.provider().clone(),
            "Relay".into(),
            None,
            "api_key".into(),
            CredentialRevision::new(2).unwrap(),
            None,
        );
    }
    let result = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(super::execution::frozen_profile(), CancellationToken::new()),
        )
        .await;
    assert!(matches!(result,Err(error) if error.kind()==ProviderErrorKind::NoEligibleAccount));
    assert_eq!(fixture.store.active_leases(), 0);
}

#[tokio::test]
async fn fixed_account_diagnostic_works_without_catalog_or_google_project() {
    use gateway_core::{
        account::{AccountSelectionPolicy, RotationStrategy},
        engine::{
            AccountAttemptContext, AttemptContext, ModelRequestId, RequestAttemptContext,
            probe::AccountProbeTarget,
        },
        policy::ClientApiKeyId,
    };
    use std::{num::NonZeroU32, time::SystemTime};
    let upstream = MockServer::start().await;
    Mock::given(path("/v1beta/models/fixture-model:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}),
        ))
        .expect(1)
        .mount(&upstream)
        .await;
    let fixture = Fixture::new(&upstream.uri());
    fixture
        .store
        .use_api_key(&format!("{}/v1beta", upstream.uri()));
    *fixture.store.primary().catalog.lock().unwrap() = None;
    let id = fixture
        .store
        .primary()
        .loaded
        .lock()
        .unwrap()
        .account
        .id()
        .clone();
    let attempt = AttemptContext::new(
        RequestAttemptContext::new(
            ModelRequestId::new("req_probe").unwrap(),
            ClientApiKeyId::new("key_probe").unwrap(),
        ),
        NonZeroU32::MIN,
        SystemTime::now() + Duration::from_secs(5),
        AccountSelectionPolicy::new(RotationStrategy::Smart, NonZeroU32::MIN),
        AccountAttemptContext::diagnostic(
            Default::default(),
            AccountProbeTarget::ConnectionTest(id),
            None,
        ),
        None,
        CancellationToken::new(),
    );
    let events = fixture
        .provider
        .clone()
        .execute(request(false), attempt)
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert!(events.iter().any(|event| event.has_client_event()));
    assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
    assert_eq!(fixture.store.active_leases(), 0);
}

#[tokio::test]
async fn unauthorized_key_is_invalidated_without_expiring_an_oauth_token() {
    let upstream = MockServer::start().await;
    Mock::given(path("/v1beta/models/fixture-model:generateContent"))
        .respond_with(
            ResponseTemplate::new(401)
                .set_body_json(json!({"error":{"message":"rejected fixture-key"}})),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    let fixture = Fixture::new(&upstream.uri());
    fixture
        .store
        .use_api_key(&format!("{}/v1beta", upstream.uri()));
    let error = fixture
        .provider
        .clone()
        .execute(
            request(false),
            context(super::execution::frozen_profile(), CancellationToken::new()),
        )
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ProviderErrorKind::Unauthorized);
    assert!(error.raw_upstream_error().is_none());
    assert_eq!(
        fixture
            .store
            .primary()
            .loaded
            .lock()
            .unwrap()
            .account
            .credential_state(),
        CredentialState::Invalid
    );
    assert!(!fixture.store.expired.load(Ordering::SeqCst));
    assert_eq!(fixture.store.active_leases(), 0);
}

#[tokio::test]
async fn cancellation_releases_the_key_account_lease_without_sending() {
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    fixture
        .store
        .use_api_key(&format!("{}/v1beta", upstream.uri()));
    let cancellation = CancellationToken::new();
    let mut stream = fixture
        .provider
        .clone()
        .execute(
            request(true),
            context(super::execution::frozen_profile(), cancellation.clone()),
        )
        .await
        .unwrap();
    cancellation.cancel();
    assert_eq!(
        stream.next().await.unwrap().unwrap_err().kind(),
        ProviderErrorKind::Cancelled
    );
    drop(stream);
    tokio::time::timeout(Duration::from_secs(1), async {
        while fixture.store.active_leases() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(upstream.received_requests().await.unwrap().is_empty());
}
