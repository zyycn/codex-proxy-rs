//! 验证 OpenAI 凭据删除、导入错误、授权重试与重新授权边界

use gateway_core::account::ProviderAccountId;

use gateway_admin::{
    model::provider_credentials::{
        AuthorizationMutationTarget, CompleteAuthorization, ImportCredentials, StartAuthorization,
    },
    ports::provider::ProviderAdminErrorKind,
};

use super::super::accounts::{
    FakeAccountStore, FakeProviderAdmin, context, document, events, recorded, revision,
};
use super::service;

#[tokio::test]
async fn openai_delete_should_commit_then_release_provider_resources() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let store = FakeAccountStore::new("openai", events.clone());
    let services = service(provider, store.clone()).await;

    let results = services
        .credentials()
        .delete(
            &context("request-openai"),
            vec![(
                gateway_core::routing::ProviderKind::new("openai").unwrap(),
                ProviderAccountId::new("acct_test").unwrap(),
            )],
        )
        .await
        .expect("delete credential");
    assert!(matches!(
        results.as_slice(),
        [gateway_admin::model::BatchResult::Completed(Ok(_))]
    ));

    assert_eq!(
        recorded(&events),
        [
            "store.builtin_account_identities",
            "store.delete",
            "provider.account_unavailable",
            "provider.account_facts_changed",
        ]
    );
    assert_eq!(store.audit_requests(), ["request-openai"]);
}

#[tokio::test]
async fn openai_import_should_expose_only_explicit_public_errors_without_committing() {
    use gateway_admin::model::{AdminErrorKind, problem::ProviderError};

    for (problem, expected_kind, expected_type) in [
        (
            ProviderError::PatRejected,
            AdminErrorKind::Invalid,
            "/problems/provider/pat-rejected",
        ),
        (
            ProviderError::PatUnavailable,
            AdminErrorKind::Unavailable,
            "/problems/provider/pat-unavailable",
        ),
        (
            ProviderError::InvalidPatProfile,
            AdminErrorKind::BadGateway,
            "/problems/provider/invalid-pat-profile",
        ),
    ] {
        let events = events();
        let provider = FakeProviderAdmin::new("openai", events.clone());
        provider.fail_next_with_problem(problem);
        let store = FakeAccountStore::new("openai", events.clone());
        let services = service(provider, store.clone()).await;
        let error = services
            .credentials()
            .for_provider(&gateway_core::routing::ProviderKind::new("openai").unwrap())
            .unwrap()
            .import_document(ImportCredentials {
                outbound_proxy_id: None,
                settings: None,
                context: context("import-openai-pat-failure"),
                document: document(),
            })
            .await
            .expect_err("validation must fail before committing accounts");
        assert_eq!(error.kind(), expected_kind);
        assert_eq!(error.problem().type_uri, expected_type);
        assert!(
            !serde_json::to_string(error.problem())
                .unwrap()
                .contains("secret token")
        );
        assert!(!format!("{error:?}").contains("secret token"));
        assert_eq!(recorded(&events), ["provider.prepare_import"]);
        assert!(store.audit_requests().is_empty());
    }
}

#[tokio::test]
async fn openai_authorization_store_failure_should_release_claim_for_retry() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    provider.retry_authorization_after_abort();
    let store = FakeAccountStore::new("openai", events.clone());
    store.fail_next_commit();
    let services = service(provider.clone(), store).await;
    let command = || CompleteAuthorization {
        settings: None,
        context: context("oauth-store-retry"),
        flow_id: "flow-test".to_owned(),
        callback_url: "http://localhost/callback?code=test&state=test".to_owned(),
    };

    services
        .credentials()
        .for_provider(&gateway_core::routing::ProviderKind::new("openai").unwrap())
        .unwrap()
        .start_authorization(StartAuthorization {
            outbound_proxy: None,
            context: context("oauth-store-retry"),
            name: "new OpenAI credential".to_owned(),
            reauthorization: None,
        })
        .await
        .expect("start authorization");
    services
        .credentials()
        .complete_authorization(
            &gateway_core::routing::ProviderKind::new("openai").unwrap(),
            command(),
        )
        .await
        .expect_err("Store commit must fail");
    services
        .credentials()
        .complete_authorization(
            &gateway_core::routing::ProviderKind::new("openai").unwrap(),
            command(),
        )
        .await
        .expect("released claim must permit retry");

    provider.wait_for_quota_requests(1).await;

    assert_eq!(
        recorded(&events),
        [
            "provider.start_authorization",
            "provider.complete_authorization",
            "store.commit_authorization",
            "authorization_guard.abort",
            "provider.complete_authorization",
            "store.commit_authorization",
            "authorization_guard.commit",
            "provider.account_facts_changed",
            "store.load_account_record",
            "provider.quota",
        ]
    );
    assert!(provider.pending().is_none());
}

#[tokio::test]
async fn openai_import_provider_error_should_not_touch_store_transaction() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    provider.fail_next(ProviderAdminErrorKind::Invalid);
    let store = FakeAccountStore::new("openai", events.clone());
    let services = service(provider, store).await;

    services
        .credentials()
        .for_provider(&gateway_core::routing::ProviderKind::new("openai").unwrap())
        .unwrap()
        .import_document(ImportCredentials {
            outbound_proxy_id: None,
            settings: None,
            context: context("import-openai-error"),
            document: document(),
        })
        .await
        .expect_err("invalid Provider document");

    assert_eq!(recorded(&events), ["provider.prepare_import"]);
}

#[tokio::test]
async fn openai_reauthorization_should_commit_after_credential_revision_advances() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let store = FakeAccountStore::new("openai", events.clone());
    let services = service(provider.clone(), store.clone()).await;
    services
        .credentials()
        .for_provider(&gateway_core::routing::ProviderKind::new("openai").unwrap())
        .unwrap()
        .start_authorization(StartAuthorization {
            outbound_proxy: None,
            context: context("oauth-start-openai"),
            name: "reauthorize".to_owned(),
            reauthorization: Some(ProviderAccountId::new("acct_test").expect("account ID")),
        })
        .await
        .expect("start reauthorization");

    let pending = provider.pending().expect("pending envelope");
    assert_eq!(pending.provider_kind().as_str(), "openai");
    assert_eq!(
        pending.owner_binding().started_request_id(),
        "oauth-start-openai"
    );
    assert!(matches!(
        pending.target(),
        AuthorizationMutationTarget::Reauthorize { account_id }
            if account_id.as_str() == "acct_test"
    ));
    assert!(!format!("{pending:?}").contains("admin-test"));

    provider.set_current_credential_revision(revision(2));

    let result = services
        .credentials()
        .complete_authorization(
            &gateway_core::routing::ProviderKind::new("openai").unwrap(),
            CompleteAuthorization {
                settings: None,
                context: context("oauth-complete-openai"),
                flow_id: "flow-test".to_owned(),
                callback_url: "http://localhost/callback?code=test&state=test".to_owned(),
            },
        )
        .await
        .expect("complete reauthorization");

    provider.wait_for_quota_requests(1).await;

    assert_eq!(result.credential_revision, Some(revision(3)));

    assert_eq!(
        recorded(&events),
        [
            "store.credential_details",
            "provider.start_authorization",
            "provider.complete_authorization",
            "store.commit_authorization",
            "guard.finish",
            "provider.account_facts_changed",
            "store.load_account_record",
            "provider.quota",
        ]
    );
    assert_eq!(provider.quota_requests().len(), 1);
    assert_eq!(store.audit_requests(), ["oauth-complete-openai"]);
}

#[tokio::test]
async fn reauthorization_with_import_settings_releases_claim_without_committing() {
    let events = events();
    let provider = FakeProviderAdmin::new("openai", events.clone());
    let store = FakeAccountStore::new("openai", events.clone());
    let services = service(provider, store.clone()).await;
    services
        .credentials()
        .for_provider(&gateway_core::routing::ProviderKind::new("openai").unwrap())
        .unwrap()
        .start_authorization(StartAuthorization {
            outbound_proxy: None,
            context: context("reauthorization-settings"),
            name: "existing account".to_owned(),
            reauthorization: Some(ProviderAccountId::new("acct_test").expect("account ID")),
        })
        .await
        .expect("start reauthorization");
    let error = services
        .credentials()
        .complete_authorization(
            &gateway_core::routing::ProviderKind::new("openai").unwrap(),
            CompleteAuthorization {
                settings: Some(super::super::accounts::import_settings()),
                context: context("reauthorization-settings"),
                flow_id: "flow-test".to_owned(),
                callback_url: "http://localhost/callback?code=test&state=test".to_owned(),
            },
        )
        .await
        .expect_err("reauthorization must preserve settings");
    assert_eq!(error.kind(), gateway_admin::model::AdminErrorKind::Invalid);
    assert!(!recorded(&events).contains(&"store.commit_authorization"));
    assert!(store.import_settings().is_empty());
}
