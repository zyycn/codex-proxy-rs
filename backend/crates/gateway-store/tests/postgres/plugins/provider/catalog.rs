//! 模型发布受账号归属、目录版本和显式授权约束

use super::{Fixture, context, instance, owner};
use gateway_admin::{
    model::plugin_provider::{DeleteProviderAccount, ProviderModel, PublishProviderModels},
    ports::{plugin_resources::PluginResourceStore, plugins::PluginStore},
};

#[tokio::test]
async fn publishing_and_deleting_never_turn_an_explicit_allowlist_into_global_access() {
    let Some(f) = Fixture::new("provider_catalog").await else {
        return;
    };
    let account = f.account("one").await;
    let store = &f.store;
    let revision = store.load_instances().await.unwrap().config_revision;
    let second = store
        .save_instance(
            instance(&f.instance.artifact_sha256, "p-second"),
            revision,
            &context(),
        )
        .await
        .unwrap();
    let publish = |revision| PublishProviderModels {
        expected_revision: revision,
        models: vec![ProviderModel {
            id: "chat".into(),
            upstream_model: "private".into(),
            account_ids: vec![account.account_id.clone()],
            definition: serde_json::json!({}),
        }],
    };
    assert!(
        store
            .publish_provider_models(&owner(&second.instance), publish(0), &context())
            .await
            .is_err()
    );
    let target = &f.owner;
    assert_eq!(store.provider_models(target).await.unwrap().revision, 0);
    let empty = store
        .publish_provider_models(
            target,
            PublishProviderModels {
                expected_revision: 0,
                models: vec![],
            },
            &context(),
        )
        .await
        .unwrap();
    assert_eq!(empty.value.revision, 1);
    let context_a = context();
    let context_b = context();
    let (a, b) = tokio::join!(
        store.publish_provider_models(target, publish(1), &context_a),
        store.publish_provider_models(target, publish(1), &context_b)
    );
    let catalog = match (a, b) {
        (Err(_), Ok(result)) | (Ok(result), Err(_)) => result.value,
        _ => panic!("并发发布中应该只有一个版本提交成功"),
    };
    assert_eq!(catalog.revision, 2);
    assert!(
        store
            .publish_provider_models(target, publish(2), &context())
            .await
            .unwrap()
            .revision
            .is_none()
    );
    let snapshot = store.provider_snapshot(&target.instance_id).await.unwrap();
    assert_eq!(snapshot.catalog, catalog);
    let delete = || DeleteProviderAccount {
        account_id: account.account_id.clone(),
        expected_revision: account.revision,
    };
    assert!(
        store
            .delete_provider_account(target, delete(), &context())
            .await
            .is_err()
    );
    assert_eq!(store.provider_models(target).await.unwrap(), catalog);
    store
        .publish_provider_models(
            target,
            PublishProviderModels {
                expected_revision: 2,
                models: vec![],
            },
            &context(),
        )
        .await
        .unwrap();
    store
        .delete_provider_account(target, delete(), &context())
        .await
        .unwrap();
    let replacement = f.account("one").await;
    assert_ne!(replacement.account_id, account.account_id);
    assert!(replacement.revision > account.revision);
    f.db.close().await;
}
