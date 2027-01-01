//! 目录查询恢复、缓存更新、分组与能力发布

use crate::support::Fixture;
use gateway_core::{engine::provider::Provider, lifecycle::CancellationToken};
use serde_json::json;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

#[tokio::test]
async fn missing_catalog_is_retried_and_published_after_transient_failure() {
    let upstream = MockServer::start().await;
    crate::support::projectless(&upstream).await;
    let fixture = Fixture::new(&upstream.uri());
    *fixture.store.primary().catalog.lock().unwrap() = None;
    let failed = Mock::given(path("/v1alpha:fetchConfig"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount_as_scoped(&upstream)
        .await;
    assert!(
        fixture
            .catalog
            .reconcile(&CancellationToken::new())
            .await
            .is_err()
    );
    assert!(
        fixture
            .provider
            .query_model_capabilities()
            .await
            .unwrap()
            .is_empty()
    );
    drop(failed);

    Mock::given(path("/v1alpha:fetchConfig"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(crate::support::aicode_config(
                json!({"models":{"fixture-model":{"displayName":"Fixture Model"}}}),
            )),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    let generation = fixture.provider.catalog_generation();
    fixture
        .catalog
        .reconcile(&CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        fixture
            .provider
            .query_model_capabilities()
            .await
            .unwrap()
            .len(),
        1
    );
    assert_ne!(fixture.provider.catalog_generation(), generation);
    fixture
        .catalog
        .reconcile(&CancellationToken::new())
        .await
        .unwrap();
}

#[tokio::test]
async fn passive_worker_observes_catalog_changes_from_another_instance() {
    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    fixture
        .store
        .background_refresh
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let cancel = CancellationToken::new();
    fixture.catalog.reconcile(&cancel).await.unwrap();
    let generation = fixture.provider.catalog_generation();
    *fixture.store.primary().catalog.lock().unwrap() = None;
    fixture.catalog.reconcile(&cancel).await.unwrap();
    assert!(fixture.provider.catalog_generation() > generation);
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn parsed_catalog_follows_body_changes_and_live_account_eligibility() {
    let fixture = Fixture::new("http://127.0.0.1:1");
    let scope = fixture.store.account_scope();
    assert_eq!(
        fixture
            .catalog
            .client_model_catalog(&scope)
            .await
            .unwrap()
            .len(),
        1
    );
    let generation = fixture.provider.catalog_generation();
    {
        let mut stored = fixture.store.primary().catalog.lock().unwrap();
        stored.as_mut().unwrap().1 =
            serde_json::to_vec(&json!({"models":{"replacement":{"displayName":"Replacement"}}}))
                .unwrap()
                .into();
    }
    let models = fixture.catalog.client_model_catalog(&scope).await.unwrap();
    assert_eq!(models[0].model.as_str(), "replacement");
    assert!(fixture.provider.catalog_generation() > generation);
    {
        let mut loaded = fixture.store.primary().loaded.lock().unwrap();
        loaded.account = loaded.account.clone().with_account_facts(
            false,
            gateway_core::account::CredentialState::Ready,
            gateway_core::account::QuotaState::unknown(),
            None,
            None,
        );
    }
    assert!(
        fixture
            .catalog
            .client_model_catalog(&scope)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn paused_account_reads_only_its_registered_local_catalog() {
    use crate::credential::catalog::CatalogQuery;
    use gateway_admin::ports::provider::ProviderAdminErrorKind;

    let upstream = MockServer::start().await;
    let fixture = Fixture::new(&upstream.uri());
    let account = fixture.store.primary();
    let id = {
        let mut loaded = account.loaded.lock().unwrap();
        loaded.account = loaded.account.clone().with_proxy_paused(true);
        loaded.account.id().clone()
    };
    let generation = fixture.provider.catalog_generation();
    let read = || fixture.catalog.account_models(&id, CatalogQuery::Read);
    let saved = read().await.unwrap();
    assert_eq!(saved.models[0].id.as_str(), "fixture-model");
    assert_eq!(fixture.provider.catalog_generation(), generation);

    account.catalog.lock().unwrap().as_mut().unwrap().0.etag = Some("genai_api_key_v1".into());
    let failure = read().await.unwrap_err();
    assert_eq!(failure.kind(), ProviderAdminErrorKind::Conflict);
    assert!(upstream.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn simultaneous_catalog_queries_share_one_upstream_request() {
    let server = MockServer::start().await;
    crate::support::projectless(&server).await;
    Mock::given(path("/v1alpha:fetchConfig"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_millis(50))
                .set_body_json(crate::support::aicode_config(
                    json!({"models":{"shared":{"displayName":"Shared"}}}),
                )),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = Fixture::new(&server.uri());
    let id = fixture
        .store
        .primary()
        .loaded
        .lock()
        .unwrap()
        .account
        .id()
        .clone();
    for result in futures::future::join_all((0..8).map(|_| {
        fixture
            .catalog
            .account_models(&id, crate::credential::catalog::CatalogQuery::Refresh)
    }))
    .await
    {
        assert_eq!(result.unwrap().models[0].id.as_str(), "shared");
    }
}

#[tokio::test]
async fn credential_revision_change_replaces_the_cached_catalog() {
    use gateway_core::account::{CredentialRevision, CredentialState, ProviderAccount, QuotaState};
    let upstream = MockServer::start().await;
    crate::support::projectless(&upstream).await;
    let fixture = Fixture::new(&upstream.uri());
    fixture
        .catalog
        .reconcile(&CancellationToken::new())
        .await
        .unwrap();
    assert!(upstream.received_requests().await.unwrap().is_empty());
    let generation = fixture.provider.catalog_generation();
    {
        let mut loaded = fixture.store.primary().loaded.lock().unwrap();
        let account = &loaded.account;
        loaded.account = ProviderAccount::new(
            account.id().clone(),
            account.provider().clone(),
            account.name().into(),
            account.upstream_user_id().map(str::to_owned),
            "oauth".into(),
            CredentialRevision::new(2).unwrap(),
            account.access_token_expires_at(),
        )
        .with_account_facts(
            true,
            CredentialState::Ready,
            QuotaState::unknown(),
            None,
            None,
        );
    }

    Mock::given(path("/v1alpha:fetchConfig"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(crate::support::aicode_config(
                json!({"models":{"rotated-model":{"displayName":"Rotated Model"}}}),
            )),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    fixture
        .catalog
        .reconcile(&CancellationToken::new())
        .await
        .unwrap();
    assert_ne!(fixture.provider.catalog_generation(), generation);
    {
        let stored = fixture.store.primary().catalog.lock().unwrap();
        let (observation, catalog) = stored.as_ref().unwrap();
        assert_eq!(observation.revision, CredentialRevision::new(2).unwrap());
        let catalog: serde_json::Value = serde_json::from_slice(catalog).unwrap();
        assert!(catalog.get("project").is_none());
        assert!(catalog["models"].get("rotated-model").is_some());
        assert!(catalog["models"].get("fixture-model").is_none());
    }
    fixture
        .catalog
        .reconcile(&CancellationToken::new())
        .await
        .unwrap();
}

#[tokio::test]
async fn native_catalog_preserves_upstream_objects_without_chat_menu_filtering() {
    use gateway_core::routing::ProviderModelContent;
    let upstream = MockServer::start().await;
    crate::support::projectless(&upstream).await;
    let fixture = Fixture::new(&upstream.uri());
    *fixture.store.primary().catalog.lock().unwrap() = None;
    let document = json!({
        "models": {
            "chat-model": {"displayName":"Chat","tagTitle":"New","tagDescription":"Leaving on Nov 30.","quotaInfo":{"remainingFraction":0.5}},
            "gemini-3.1-flash-image": {"displayName":"Image","unknownImageMetadata":{"future":true}},
            "gemini-3.5-flash-lite": {"displayName":"Search"},
            "future-helper": {"unknown":[1,{"newCapability":true}]}
        },
        "agentModelSorts":[{"groups":[{"modelIds":["chat-model"],"futureGroupField":"keep"}]}],
        "imageGenerationModelIds":["gemini-3.1-flash-image"],
        "webSearchModelIds":["gemini-3.5-flash-lite"],
        "futureCatalogField":{"values":[1,2,3]}
    });

    Mock::given(path("/v1alpha:fetchConfig"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(crate::support::aicode_config(&document)),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    fixture
        .catalog
        .reconcile(&CancellationToken::new())
        .await
        .unwrap();
    let native = crate::support::aicode_config(&document);
    let mut expected =
        json!({"models":{}, "agySurfaceConfig":native["agySurfaceConfig"],"availableModels":[]});
    for experience in native["availableExperiences"].as_array().unwrap() {
        let id = experience["name"].as_str().unwrap();
        let mut model = experience["model"].clone();
        model["supportedGenerationMethods"] = json!(["generateContent"]);
        expected["models"][id] = model;
    }
    {
        let stored = fixture.store.primary().catalog.lock().unwrap();
        let actual: serde_json::Value =
            serde_json::from_slice(&stored.as_ref().unwrap().1).unwrap();
        assert_eq!(actual, expected);
    }
    let entries = fixture
        .catalog
        .client_model_catalog(&fixture.store.account_scope())
        .await
        .unwrap();
    assert_eq!(entries.len(), expected["models"].as_object().unwrap().len());
    for entry in entries {
        let ProviderModelContent::Native(payload) = entry.content else {
            panic!("expected native model");
        };
        let actual: serde_json::Value = serde_json::from_slice(payload.body()).unwrap();
        assert_eq!(actual, expected["models"][entry.model.as_str()]);
    }
}

#[tokio::test]
async fn reasoning_groups_bind_each_level_to_accounts_declaring_the_same_target() {
    use gateway_core::account::ProviderAccountStore;

    let fixture = Fixture::with_two_accounts("http://127.0.0.1:1");
    let aicode = json!({
        "agySurfaceConfig": {},
        "models": {
            "family-reasoned": {"modelId":"family","generationConfig":{"thinkingConfig":{"thinkingLevel":"MEDIUM"}}},
            "family-high": {"modelId":"family","generationConfig":{"thinkingConfig":{"thinkingLevel":"HIGH"}}},
            "family-minimal": {"modelId":"family","generationConfig":{"thinkingConfig":{"thinkingLevel":"MINIMAL"}}}
        }
    });
    let cloud_code = json!({
        "groupedModels": {
            "family": {"supportedThinkingLevels": [
                {"thinkingSuffix":"LOW"}, {"thinkingSuffix":"medium"}, {"thinkingSuffix":"high"},
                {"thinkingSuffix":"minimal"}, {"thinkingSuffix":"bad--level"}
            ]}
        },
        "models": {
            "family-low": {}, "family-medium": {}, "family-high": {},
            "family-bad--level": {}, "family-undeclared": {}
        }
    });
    for (accounts, _) in fixture.catalog.catalogs().await.unwrap() {
        let account = &accounts[0];
        let document = if account.account_id.as_str() == "acct_fixture" {
            &aicode
        } else {
            &cloud_code
        };
        assert!(
            fixture
                .store
                .save_account_catalog(account, &serde_json::to_vec(document).unwrap())
                .await
                .unwrap()
        );
    }
    let models = fixture.provider.query_model_capabilities().await.unwrap();
    let family = models
        .iter()
        .find(|m| m.upstream_model().as_str() == "family")
        .unwrap();
    let variants = family.capabilities().reasoning_variants();
    assert_eq!(
        variants
            .iter()
            .map(|(level, variant)| (
                level.as_str(),
                variant.model.as_str(),
                variant
                    .accounts
                    .iter()
                    .map(|id| id.as_str())
                    .collect::<Vec<_>>(),
            ))
            .collect::<Vec<_>>(),
        [
            ("high", "family-high", vec!["acct_fixture", "acct_standby"]),
            ("low", "family-low", vec!["acct_standby"]),
            ("medium", "family-reasoned", vec!["acct_fixture"]),
            ("minimal", "family-minimal", vec!["acct_fixture"]),
        ]
    );
}

#[tokio::test]
async fn native_catalog_selects_whole_objects_only_from_authorized_sources() {
    use gateway_core::account::ProviderAccountStore;
    use gateway_core::routing::ProviderModelContent;
    let upstream = MockServer::start().await;
    let fixture = Fixture::with_two_accounts(&upstream.uri());
    for (accounts, catalog) in fixture.catalog.catalogs().await.unwrap() {
        let mut document = serde_json::to_value(catalog.as_ref()).unwrap();
        document["models"]["fixture-model"] = if accounts[0].account_id.as_str() == "acct_fixture" {
            json!({"displayName":"Primary","primaryOnly":true})
        } else {
            json!({"displayName":"Standby","standbyOnly":true})
        };
        assert!(
            fixture
                .store
                .save_account_catalog(&accounts[0], &serde_json::to_vec(&document).unwrap())
                .await
                .unwrap()
        );
    }
    let scope = fixture.store.account_scope();
    for (scope, expected) in [
        (
            scope.as_ref().clone(),
            json!({"displayName":"Primary","primaryOnly":true}),
        ),
        (
            scope.excluding_account(
                gateway_core::account::ProviderAccountId::new("acct_fixture").unwrap(),
            ),
            json!({"displayName":"Standby","standbyOnly":true}),
        ),
    ] {
        let entries = fixture.catalog.client_model_catalog(&scope).await.unwrap();
        assert_eq!(entries.len(), 1);
        let ProviderModelContent::Native(payload) = &entries[0].content else {
            panic!("expected native model");
        };
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(payload.body()).unwrap(),
            expected
        );
    }
    assert!(upstream.received_requests().await.unwrap().is_empty());
}
