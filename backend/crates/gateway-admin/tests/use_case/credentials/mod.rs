//! 验证账号归属分派，并组织凭据导入、授权与提交边界测试

mod initial_quota;
mod openai;
mod peer;

use std::sync::Arc;

use gateway_admin::AdminServices;
use gateway_admin::model::{
    AdminErrorKind,
    provider_credentials::{CredentialMutation, RotateCredential},
};
use gateway_core::account::ProviderAccountId;

use super::{
    AdminHarness,
    accounts::{
        FakeAccountStore, FakeProviderAdmin, account_record, context, document, events, recorded,
        revision,
    },
};

async fn service(provider: Arc<FakeProviderAdmin>, store: Arc<FakeAccountStore>) -> AdminServices {
    AdminHarness::new()
        .provider(provider)
        .accounts(store)
        .build()
        .await
}

#[tokio::test]
async fn account_rotation_should_dispatch_by_saved_provider_for_each_authentication_kind() {
    for kind in ["openai", "xai", "antigravity"] {
        for authentication in ["oauth", "api_key"] {
            let store_events = events();
            let mut account = account_record(kind);
            account.authentication_kind = authentication.to_owned();
            if authentication == "api_key" {
                account.upstream_user_id = None;
                account.has_refresh_token = false;
                account.access_token_expires_at = None;
                account.next_refresh_at = None;
            }
            let account_id = ProviderAccountId::new(account.id.clone()).unwrap();
            let store = FakeAccountStore::with_account(account, store_events.clone());
            let mut harness = AdminHarness::new().accounts(store.clone());
            let mut provider_events = Vec::new();
            for registered_kind in ["openai", "xai", "antigravity"] {
                let calls = events();
                harness = harness.provider(FakeProviderAdmin::new(registered_kind, calls.clone()));
                provider_events.push((registered_kind, calls));
            }
            let services = harness.build().await;
            let result = services
                .credentials()
                .for_account(&account_id)
                .await
                .expect("select saved provider")
                .rotate(RotateCredential {
                    mutation: CredentialMutation {
                        context: context("rotate-account-connection"),
                        account_id: account_id.clone(),
                    },
                    settings: None,
                    provider_material: document(),
                })
                .await
                .expect("rotate selected account");

            assert_eq!(result.account_id, account_id);
            assert_eq!(result.credential_revision, Some(revision(2)));
            assert_eq!(store.audit_requests(), ["rotate-account-connection"]);
            assert_eq!(
                recorded(&store_events),
                [
                    "store.load_account_record",
                    "store.credential_details",
                    "store.commit_rotation",
                ]
            );
            for (registered_kind, calls) in provider_events {
                let expected: &[&str] = if registered_kind == kind {
                    &[
                        "provider.prepare_rotation",
                        "guard.finish",
                        "provider.account_facts_changed",
                    ]
                } else {
                    &[]
                };
                assert_eq!(recorded(&calls), expected, "{kind}/{authentication}");
            }
        }
    }
}

#[tokio::test]
async fn missing_account_should_stop_credential_dispatch_before_provider_or_store_mutation() {
    let store_events = events();
    let provider_events = events();
    let store = FakeAccountStore::new("openai", store_events.clone());
    let mut harness = AdminHarness::new().accounts(store.clone());
    for kind in ["openai", "xai", "antigravity"] {
        harness = harness.provider(FakeProviderAdmin::new(kind, provider_events.clone()));
    }
    let services = harness.build().await;
    let error = services
        .credentials()
        .for_account(&ProviderAccountId::new("acct_missing").unwrap())
        .await
        .err()
        .expect("missing account must fail before selecting a provider");

    assert_eq!(error.kind(), AdminErrorKind::NotFound);
    assert_eq!(recorded(&store_events), ["store.load_account_record"]);
    assert!(recorded(&provider_events).is_empty());
    assert!(store.audit_requests().is_empty());
}
