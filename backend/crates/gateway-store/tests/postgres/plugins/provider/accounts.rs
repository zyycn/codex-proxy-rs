//! 账号资源键幂等，管理事实与凭据按提交结果同步生效

use super::{Fixture, context, create_account};
use gateway_admin::{
    model::plugin_provider::ProviderCredentialRequest,
    ports::{plugin_resources::PluginResourceStore, plugins::PluginStore},
};
use secrecy::ExposeSecret as _;

#[tokio::test]
async fn unchanged_management_facts_preserve_the_credential_and_revision() {
    let Some(f) = Fixture::new("provider_account").await else {
        return;
    };
    let store = &f.store;
    let owner = &f.owner;
    assert!(
        store
            .list_provider_accounts(owner)
            .await
            .unwrap()
            .is_empty()
    );
    let first = f.account("one").await;
    let read = || ProviderCredentialRequest {
        account_id: first.account_id.clone(),
        credential_revision: first.credential_revision,
    };
    let initial = store.provider_credential(owner, read()).await.unwrap();
    let duplicate = store
        .save_provider_account(owner, create_account("one"), &context())
        .await
        .unwrap();
    assert_eq!(duplicate.value, first);
    assert!(duplicate.revision.is_none());
    let mut unchanged = create_account("one");
    unchanged.expected_revision = Some(first.revision);
    unchanged.credential = None;
    let saved = store
        .save_provider_account(owner, unchanged, &context())
        .await
        .unwrap();
    assert!(saved.revision.is_none());
    assert_eq!(saved.value, first);

    let mut edit = create_account("one");
    edit.expected_revision = Some(first.revision);
    edit.credential = None;
    edit.max_concurrency = 3;
    let edited = store
        .save_provider_account(owner, edit, &context())
        .await
        .unwrap()
        .value;
    assert_eq!(edited.max_concurrency, 3);
    assert!(edited.revision > first.revision);
    assert_eq!(edited.credential_revision, first.credential_revision);
    let after = store.provider_credential(owner, read()).await.unwrap();
    assert!(after.expose_secret() == initial.expose_secret());

    let revision = store.load_instances().await.unwrap().config_revision;
    for malformed in [Some("broken"), Some("[]"), None] {
        let mut invalid = create_account("one");
        invalid.expected_revision = Some(edited.revision);
        invalid.name = "discarded".into();
        invalid.authentication_kind = "other".into();
        invalid.credential = malformed.map(Into::into);
        assert!(
            store
                .save_provider_account(owner, invalid, &context())
                .await
                .is_err()
        );
    }
    assert_eq!(
        store.load_instances().await.unwrap().config_revision,
        revision
    );
    assert_eq!(store.list_provider_accounts(owner).await.unwrap(), [edited]);
    assert!(
        store
            .provider_credential(owner, read())
            .await
            .unwrap()
            .expose_secret()
            == initial.expose_secret()
    );
    f.db.close().await;
}
