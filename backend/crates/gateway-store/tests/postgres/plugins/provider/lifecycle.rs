//! 同包多实例的登记、停用、替换和卸载都不能转移原有身份

use super::{Fixture, context, instance, owner};
use gateway_admin::{
    model::{
        plugin_provider::{DeleteProviderAccount, ProviderCredentialRequest},
        plugins::{
            instances::PluginInstanceReplacement,
            state::{PluginStateCommit, PluginStateConfiguration},
        },
    },
    ports::{plugin_resources::PluginResourceStore, plugins::PluginStore},
};

#[tokio::test]
async fn same_artifact_instances_cannot_claim_each_others_platform_or_resources() {
    let Some(f) = Fixture::new("provider_lifecycle").await else {
        return;
    };
    let account = f.account("one").await;
    let store = &f.store;
    let digest = &f.instance.artifact_sha256;
    let revision = store.load_instances().await.unwrap().config_revision;
    assert!(
        store
            .save_instance(instance(digest, "p-test"), revision, &context())
            .await
            .is_err()
    );
    let mut renamed = f.instance.clone();
    renamed.configuration["provider_id"] = "p-renamed".into();
    assert!(
        store
            .save_instance(renamed, revision, &context())
            .await
            .is_err()
    );
    let second = store
        .save_instance(instance(digest, "p-second"), revision, &context())
        .await
        .unwrap();
    let other = owner(&second.instance);
    let snapshot = store.load_instances().await.unwrap();
    assert_eq!(snapshot.instances.iter().filter(|i| i.enabled).count(), 2);
    assert!(
        store
            .list_provider_accounts(&other)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .provider_credential(
                &other,
                ProviderCredentialRequest {
                    account_id: account.account_id.clone(),
                    credential_revision: 1
                }
            )
            .await
            .is_err()
    );
    assert!(
        store
            .delete_provider_account(
                &other,
                DeleteProviderAccount {
                    account_id: account.account_id.clone(),
                    expected_revision: account.revision
                },
                &context()
            )
            .await
            .is_err()
    );
    let switched = store
        .save_instance_replacing(
            instance(digest, "p-third"),
            second.config_revision,
            PluginStateCommit {
                configuration: PluginStateConfiguration { namespaces: vec![] },
                transition_id: None,
            },
            &[PluginInstanceReplacement {
                id: f.instance.id.clone(),
                expected_revision: f.instance.revision.get(),
            }],
            &context(),
        )
        .await
        .unwrap();
    let after = store.load_instances().await.unwrap();
    assert_eq!(after.instances.len(), 3);
    assert!(
        after
            .instances
            .iter()
            .all(|i| i.enabled == (i.id != f.instance.id))
    );
    assert!(store.list_provider_accounts(&f.owner).await.is_err());
    assert!(
        store
            .list_provider_accounts(&owner(&switched.instance))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .provider_snapshot(&f.instance.id)
            .await
            .unwrap()
            .account_ids,
        std::slice::from_ref(&account.account_id)
    );
    assert!(
        store
            .save_instance(
                instance(digest, "p-test"),
                after.config_revision,
                &context()
            )
            .await
            .is_err()
    );
    let reactivated = store
        .save_instance(f.instance.clone(), after.config_revision, &context())
        .await
        .unwrap();
    assert!(store.list_provider_accounts(&f.owner).await.is_err());
    assert_eq!(
        store
            .list_provider_accounts(&owner(&reactivated.instance))
            .await
            .unwrap(),
        [account]
    );
    let mut inactive = reactivated.instance;
    inactive.enabled = false;
    let disabled = store
        .save_instance(inactive, reactivated.config_revision, &context())
        .await
        .unwrap();
    let deleted = store
        .delete_instance(&f.instance.id, disabled.config_revision, &context())
        .await
        .unwrap();
    assert!(
        store
            .provider_snapshot(&f.instance.id)
            .await
            .unwrap()
            .account_ids
            .is_empty()
    );
    assert!(
        store
            .save_instance(instance(digest, "p-test"), deleted, &context())
            .await
            .is_err()
    );
    f.db.close().await;
}
