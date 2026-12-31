//! 任务归属按实例和 Key 隔离，并发完成无法转移原账号

use super::{
    Fixture, context,
    execution::{KEY, configure_group},
    instance, owner,
};
use gateway_admin::{
    model::{
        Revision, plugin_provider::DeleteProviderAccount, plugin_resources::PluginResourceOwner,
    },
    ports::{plugin_resources::PluginResourceStore, plugins::PluginStore},
};

#[tokio::test]
async fn concurrent_completion_fixes_the_original_account_for_each_instance_and_key() {
    let Some(f) = Fixture::new("provider_task_owner").await else {
        return;
    };
    configure_group(&f).await;
    let store = &f.store;
    let first = f.account("first").await;
    let second = f.account("second").await;
    let id = &f.owner;
    let task = "task/17";
    assert_eq!(store.endpoint_account(id, KEY, task).await.unwrap(), None);
    let (a, b) = tokio::join!(
        store.bind_endpoint_account(id, KEY, task, &first.account_id),
        store.bind_endpoint_account(id, KEY, task, &second.account_id)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let (bound, rejected) = if a.is_ok() {
        (&first.account_id, &second.account_id)
    } else {
        (&second.account_id, &first.account_id)
    };
    store
        .bind_endpoint_account(id, KEY, task, bound)
        .await
        .unwrap();
    assert!(
        store
            .bind_endpoint_account(id, KEY, task, rejected)
            .await
            .is_err()
    );
    assert_eq!(
        store
            .endpoint_account(id, KEY, task)
            .await
            .unwrap()
            .as_ref(),
        Some(bound)
    );
    assert_eq!(
        store.endpoint_account(id, KEY, "other").await.unwrap(),
        None
    );
    let other_key = "another-client";
    sqlx::query("insert into client_api_keys(id,name,key,enabled,max_concurrency,requests_per_minute,created_at,updated_at)
        values($1,'Other',$2,true,0,0,now(),now())").bind(other_key).bind(format!("sk_{}","b".repeat(43)))
        .execute(&f.db.pool).await.unwrap();
    assert_eq!(
        store.endpoint_account(id, other_key, task).await.unwrap(),
        None
    );
    store
        .bind_endpoint_account(id, other_key, task, rejected)
        .await
        .unwrap();
    assert_eq!(
        store
            .endpoint_account(id, other_key, task)
            .await
            .unwrap()
            .as_ref(),
        Some(rejected)
    );

    let revision = store.load_instances().await.unwrap().config_revision;
    let other = store
        .save_instance(
            instance(&f.instance.artifact_sha256, "p-foreign"),
            revision,
            &context(),
        )
        .await
        .unwrap();
    let foreign = owner(&other.instance);
    assert_eq!(
        store.endpoint_account(&foreign, KEY, task).await.unwrap(),
        None
    );
    assert!(
        store
            .bind_endpoint_account(&foreign, KEY, task, bound)
            .await
            .is_err()
    );
    let stale = PluginResourceOwner {
        revision: Revision::new(id.revision.get() + 1).unwrap(),
        ..id.clone()
    };
    assert!(
        store
            .bind_endpoint_account(&stale, KEY, "new", bound)
            .await
            .is_err()
    );
    assert!(store.endpoint_account(&stale, KEY, task).await.is_err());
    assert_eq!(
        store
            .endpoint_account(id, KEY, task)
            .await
            .unwrap()
            .as_ref(),
        Some(bound)
    );
    sqlx::query("delete from client_api_keys where id=$1")
        .bind(other_key)
        .execute(&f.db.pool)
        .await
        .unwrap();
    assert_eq!(
        store.endpoint_account(id, other_key, task).await.unwrap(),
        None
    );
    assert!(
        store
            .bind_endpoint_account(id, other_key, task, bound)
            .await
            .is_err()
    );
    f.db.close().await;
}

#[tokio::test]
async fn task_bindings_survive_instance_updates_but_end_with_account_or_instance() {
    let Some(f) = Fixture::new("provider_task_expiry").await else {
        return;
    };
    configure_group(&f).await;
    let store = &f.store;
    let first = f.account("first").await;
    let second = f.account("second").await;
    store
        .bind_endpoint_account(&f.owner, KEY, "first", &first.account_id)
        .await
        .unwrap();
    store
        .bind_endpoint_account(&f.owner, KEY, "second", &second.account_id)
        .await
        .unwrap();
    store
        .delete_provider_account(
            &f.owner,
            DeleteProviderAccount {
                account_id: first.account_id,
                expected_revision: first.revision,
            },
            &context(),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .endpoint_account(&f.owner, KEY, "first")
            .await
            .unwrap(),
        None
    );
    let revision = store.load_instances().await.unwrap().config_revision;
    let mut instance = f.instance.clone();
    instance.name = "updated".into();
    let updated = store
        .save_instance(instance, revision, &context())
        .await
        .unwrap();
    assert!(
        store
            .endpoint_account(&f.owner, KEY, "second")
            .await
            .is_err()
    );
    assert_eq!(
        store
            .endpoint_account(&owner(&updated.instance), KEY, "second")
            .await
            .unwrap(),
        Some(second.account_id)
    );
    let mut inactive = updated.instance;
    inactive.enabled = false;
    let disabled = store
        .save_instance(inactive, updated.config_revision, &context())
        .await
        .unwrap();
    store
        .delete_instance(&f.instance.id, disabled.config_revision, &context())
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("select count(*) from plugin_endpoint_accounts")
        .fetch_one(&f.db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    f.db.close().await;
}
