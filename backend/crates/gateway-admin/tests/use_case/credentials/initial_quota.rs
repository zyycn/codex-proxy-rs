//! 验证导入与首次授权提交之后的原生额度刷新顺序及失败隔离

use std::{sync::Arc, time::Duration};

use gateway_admin::{
    model::provider_credentials::{
        CompleteAuthorization, ImportCredentials, ProviderQuotaRequest, StartAuthorization,
    },
    ports::provider::ProviderAdminErrorKind,
};
use gateway_core::{account::ProviderAccountId, routing::ProviderKind};

use super::super::accounts::{
    FakeAccountStore, FakeProviderAdmin, RecordingAccountPublication, context, document, events,
    import_settings, recorded,
};
use super::service;

fn quota_request(account_id: &str) -> ProviderQuotaRequest {
    ProviderQuotaRequest {
        account_id: ProviderAccountId::new(account_id).unwrap(),
        refresh: true,
        rolling_usage: None,
    }
}

#[tokio::test]
async fn import_commits_before_refreshing_quota_and_survives_refresh_failure() {
    for kind in ["openai", "xai"] {
        for (settings, quota_failure) in [
            (Some(import_settings()), None),
            (None, Some(ProviderAdminErrorKind::Unavailable)),
        ] {
            let events = events();
            let provider = FakeProviderAdmin::new(kind, events.clone());
            if let Some(failure) = quota_failure {
                provider.fail_next_quota(failure);
            }
            let store = FakeAccountStore::new(kind, events.clone());
            let services = service(provider.clone(), store.clone()).await;
            let result = services
                .credentials()
                .for_provider(&ProviderKind::new(kind).unwrap())
                .unwrap()
                .import_document(ImportCredentials {
                    outbound_proxy_id: None,
                    settings: settings.clone(),
                    context: context("import"),
                    document: document(),
                })
                .await
                .expect("committed import remains successful");

            provider.wait_for_quota_requests(1).await;
            assert_eq!(
                recorded(&events),
                [
                    "provider.prepare_import",
                    "store.commit_import",
                    "provider.account_facts_changed",
                    "store.load_account_record",
                    "provider.quota",
                ],
                "{kind}/{quota_failure:?}"
            );
            assert_eq!(
                result.credential_ids,
                [ProviderAccountId::new("acct_prepared").unwrap()]
            );
            assert_eq!(provider.quota_requests(), [quota_request("acct_prepared")]);
            assert_eq!(store.import_settings(), [settings]);
            assert_eq!(store.audit_requests(), ["import"]);
        }
    }
}

#[tokio::test]
async fn batch_import_refreshes_quota_for_every_imported_account() {
    for kind in ["openai", "xai"] {
        let events = events();
        let provider = FakeProviderAdmin::new(kind, events.clone());
        provider.set_import_accounts(&[("acct_first", "oauth"), ("acct_second", "oauth")]);
        let store = FakeAccountStore::new(kind, events);
        let services = service(provider.clone(), store).await;
        let result = services
            .credentials()
            .for_provider(&ProviderKind::new(kind).unwrap())
            .unwrap()
            .import_document(ImportCredentials {
                outbound_proxy_id: None,
                settings: None,
                context: context("import-batch"),
                document: document(),
            })
            .await
            .expect("import credentials");

        provider.wait_for_quota_requests(2).await;
        assert_eq!(
            result.credential_ids,
            [
                ProviderAccountId::new("acct_first").unwrap(),
                ProviderAccountId::new("acct_second").unwrap(),
            ],
            "{kind}"
        );
        assert_eq!(
            provider.quota_requests(),
            [quota_request("acct_first"), quota_request("acct_second")],
            "{kind}"
        );
    }
}

#[tokio::test]
async fn first_authorization_commits_before_refreshing_quota_and_survives_refresh_failure() {
    let unavailable = Some(ProviderAdminErrorKind::Unavailable);
    for (kind, settings, quota_failure) in [
        ("openai", Some(import_settings()), None),
        ("openai", None, unavailable),
        ("xai", None, None),
        ("xai", None, unavailable),
    ] {
        let events = events();
        let provider = FakeProviderAdmin::new(kind, events.clone());
        if let Some(failure) = quota_failure {
            provider.fail_next_quota(failure);
        }
        let store = FakeAccountStore::new(kind, events.clone());
        let services = super::AdminHarness::new()
            .provider(provider.clone())
            .accounts(store.clone())
            .snapshot(Arc::new(RecordingAccountPublication(events.clone())))
            .build()
            .await;
        let provider_kind = ProviderKind::new(kind).unwrap();
        let started = services
            .credentials()
            .for_provider(&provider_kind)
            .unwrap()
            .start_authorization(StartAuthorization {
                outbound_proxy: None,
                context: context("oauth-create"),
                name: "new credential".to_owned(),
                reauthorization: None,
            })
            .await
            .expect("start authorization");
        let command = CompleteAuthorization {
            settings: settings.clone(),
            context: context("oauth-create"),
            flow_id: started.flow_id,
            callback_url: "http://localhost/callback?code=test&state=test".to_owned(),
        };
        let result = services
            .credentials()
            .complete_authorization(&provider_kind, command.clone())
            .await
            .expect("quota observation must not fail authorization");

        provider.wait_for_quota_requests(1).await;
        let replay = services
            .credentials()
            .complete_authorization(
                &provider_kind,
                CompleteAuthorization {
                    context: context("oauth-retry"),
                    ..command
                },
            )
            .await
            .expect("return committed authorization");
        assert_eq!(replay, result);
        assert_eq!(
            recorded(&events),
            [
                "provider.start_authorization",
                "provider.complete_authorization",
                "store.commit_authorization",
                "provider.account_facts_changed",
                "snapshot.publish_committed",
                "store.load_account_record",
                "provider.quota",
                "snapshot.publish_committed",
            ],
            "{kind}/{quota_failure:?}"
        );
        assert_eq!(result.account_id.as_str(), "acct_prepared");
        assert_eq!(provider.quota_requests(), [quota_request("acct_prepared")]);
        assert_eq!(store.import_settings(), [settings]);
        assert_eq!(store.audit_requests(), ["oauth-create"]);
    }
}

#[tokio::test]
async fn credential_import_should_return_while_initial_quota_is_pending() {
    for kind in ["openai", "xai"] {
        let events = events();
        let provider = FakeProviderAdmin::new(kind, events.clone());
        let quota_release = provider.pause_next_quota();
        let store = FakeAccountStore::new(kind, events);
        let services = service(provider.clone(), store).await;
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            services
                .credentials()
                .for_provider(&ProviderKind::new(kind).unwrap())
                .unwrap()
                .import_document(ImportCredentials {
                    outbound_proxy_id: None,
                    settings: None,
                    context: context("import-slow-quota"),
                    document: document(),
                }),
        )
        .await
        .expect("committed import must not wait for quota")
        .expect("import credentials");
        provider.wait_for_quota_requests(1).await;
        assert_eq!(result.credential_ids.len(), 1);
        quota_release.send(()).expect("finish quota observation");
    }
}

#[tokio::test]
async fn xai_import_store_failure_should_not_observe_quota_or_invalidate_provider_facts() {
    let events = events();
    let provider = FakeProviderAdmin::new("xai", events.clone());
    let store = FakeAccountStore::new("xai", events.clone());
    store.fail_next_commit();
    let services = service(provider.clone(), store).await;

    services
        .credentials()
        .for_provider(&ProviderKind::new("xai").unwrap())
        .unwrap()
        .import_document(ImportCredentials {
            outbound_proxy_id: None,
            settings: None,
            context: context("import-xai-store-failure"),
            document: document(),
        })
        .await
        .expect_err("store commit fails");

    assert_eq!(
        recorded(&events),
        ["provider.prepare_import", "store.commit_import"]
    );
    assert!(provider.quota_requests().is_empty());
}
