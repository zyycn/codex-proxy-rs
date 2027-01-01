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
    ports::{
        plugin_resources::PluginResourceStore, plugins::PluginStore, store::AdminStoreErrorKind,
    },
};
use std::num::NonZeroU32;

const HOUR: NonZeroU32 = NonZeroU32::new(3600).unwrap();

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
        store.bind_endpoint_account(id, KEY, task, &first.account_id, HOUR),
        store.bind_endpoint_account(id, KEY, task, &second.account_id, HOUR)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let (bound, rejected) = if a.is_ok() {
        (&first.account_id, &second.account_id)
    } else {
        (&second.account_id, &first.account_id)
    };
    store
        .bind_endpoint_account(id, KEY, task, bound, HOUR)
        .await
        .unwrap();
    assert!(
        store
            .bind_endpoint_account(id, KEY, task, rejected, HOUR)
            .await
            .is_err()
    );
    assert_eq!(
        store
            .endpoint_account(id, KEY, task)
            .await
            .unwrap()
            .map(|b| b.account_id)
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
        .bind_endpoint_account(id, other_key, task, rejected, HOUR)
        .await
        .unwrap();
    assert_eq!(
        store
            .endpoint_account(id, other_key, task)
            .await
            .unwrap()
            .map(|b| b.account_id)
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
            .bind_endpoint_account(&foreign, KEY, task, bound, HOUR)
            .await
            .is_err()
    );
    let stale = PluginResourceOwner {
        revision: Revision::new(id.revision.get() + 1).unwrap(),
        ..id.clone()
    };
    assert!(
        store
            .bind_endpoint_account(&stale, KEY, "new", bound, HOUR)
            .await
            .is_err()
    );
    assert!(store.endpoint_account(&stale, KEY, task).await.is_err());
    assert_eq!(
        store
            .endpoint_account(id, KEY, task)
            .await
            .unwrap()
            .map(|b| b.account_id)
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
            .bind_endpoint_account(id, other_key, task, bound, HOUR)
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
        .bind_endpoint_account(&f.owner, KEY, "first", &first.account_id, HOUR)
        .await
        .unwrap();
    store
        .bind_endpoint_account(&f.owner, KEY, "second", &second.account_id, HOUR)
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
    let in_flight = store
        .endpoint_account(&f.owner, KEY, "second")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(in_flight.account_id, second.account_id);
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
            .release_endpoint_account(&f.owner, KEY, "second", &in_flight)
            .await
            .unwrap_err()
            .kind(),
        AdminStoreErrorKind::Conflict
    );
    assert_eq!(
        store
            .endpoint_account(&owner(&updated.instance), KEY, "second")
            .await
            .unwrap(),
        Some(in_flight)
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

#[tokio::test]
async fn binding_deadlines_and_releases_apply_only_to_the_original_row() {
    let Some(f) = Fixture::new("provider_task_release").await else {
        return;
    };
    configure_group(&f).await;
    let account = f.account("first").await.account_id;
    let other = f.account("second").await.account_id;
    let store = &f.store;
    let id = &f.owner;
    let task = "job";
    let bind = || store.bind_endpoint_account(id, KEY, task, &account, HOUR);
    let read = || store.endpoint_account(id, KEY, task);
    let (a, b) = tokio::join!(bind(), bind());
    a.unwrap();
    b.unwrap();
    let original = read().await.unwrap().unwrap();
    store
        .bind_endpoint_account(id, KEY, task, &account, NonZeroU32::new(7200).unwrap())
        .await
        .unwrap();
    assert_eq!(read().await.unwrap().as_ref(), Some(&original));
    let valid:bool = sqlx::query_scalar("select expires_at between now()+interval '59 minutes' and now()+interval '1 hour' from plugin_endpoint_accounts")
        .fetch_one(&f.db.pool).await.unwrap();
    assert!(valid);
    let release = || store.release_endpoint_account(id, KEY, task, &original);
    release().await.unwrap();
    release().await.unwrap();
    assert!(read().await.unwrap().is_none());
    bind().await.unwrap();
    let current = read().await.unwrap().unwrap();
    assert_ne!(current.version, original.version);
    release().await.unwrap();
    assert_eq!(read().await.unwrap().as_ref(), Some(&current));

    // 不等下一轮物理回收就能拒绝读取并允许一次新的显式创建
    sqlx::query("update plugin_endpoint_accounts set expires_at=now()")
        .execute(&f.db.pool)
        .await
        .unwrap();
    assert!(read().await.unwrap().is_none());
    store
        .bind_endpoint_account(id, KEY, task, &other, NonZeroU32::MAX)
        .await
        .unwrap();
    store
        .release_endpoint_account(id, KEY, task, &current)
        .await
        .unwrap();
    assert_eq!(read().await.unwrap().unwrap().account_id, other);
    f.db.close().await;
}

#[tokio::test]
async fn retention_skips_locked_bindings_and_only_deletes_expired_rows_in_batches() {
    use chrono::Utc;
    use gateway_admin::{
        model::retention::{RetentionPolicy, RetentionTarget},
        ports::retention::RetentionStore as _,
    };
    use gateway_store::postgres::PgRetentionRepository;

    let Some(f) = Fixture::new("provider_task_retention").await else {
        return;
    };
    configure_group(&f).await;
    let expired = f.account("expired").await.account_id;
    let live = f.account("live").await.account_id;
    for task in ["locked", "older", "old"] {
        f.store
            .bind_endpoint_account(&f.owner, KEY, task, &expired, HOUR)
            .await
            .unwrap();
    }
    f.store
        .bind_endpoint_account(&f.owner, KEY, "live", &live, HOUR)
        .await
        .unwrap();
    let expired_count=sqlx::query("update plugin_endpoint_accounts set expires_at=now()-interval '1 hour' where provider_account_id=$1")
        .bind(&expired).execute(&f.db.pool).await.unwrap().rows_affected();
    assert_eq!(expired_count, 3);

    let retention = PgRetentionRepository::new(
        f.db.pool.clone(),
        crate::postgres::observability_query_budget(),
    );
    let policy = RetentionPolicy::try_new(u32::MAX, u32::MAX, u32::MAX).unwrap();
    let purge = || {
        retention.purge_batch(
            RetentionTarget::PluginEndpointAccounts,
            Utc::now(),
            policy,
            NonZeroU32::MIN,
        )
    };
    let mut lock = f.db.pool.begin().await.unwrap();
    sqlx::query(
        "select 1 from plugin_endpoint_accounts where provider_account_id=$1 limit 1 for update",
    )
    .bind(&expired)
    .fetch_one(&mut *lock)
    .await
    .unwrap();
    for expected in [1, 1, 0] {
        assert_eq!(purge().await.unwrap(), expected);
    }
    lock.rollback().await.unwrap();
    assert_eq!(purge().await.unwrap(), 1);
    assert_eq!(purge().await.unwrap(), 0);
    assert_eq!(
        f.store
            .endpoint_account(&f.owner, KEY, "live")
            .await
            .unwrap()
            .unwrap()
            .account_id,
        live
    );
    f.db.close().await;
}

// 确认另一条语句已经阻塞在当前事务，再提交写入以检验其等待后的快照
async fn commit_when_blocking(
    f: &Fixture,
    blocker: i32,
    pending: sqlx::Transaction<'_, sqlx::Postgres>,
) {
    use std::time::Duration;

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "select exists(select from pg_stat_activity where $1 = any(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(&f.db.admin)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    pending.commit().await.unwrap();
}

#[tokio::test]
async fn native_key_deletion_protects_ownership_and_concurrent_task_bindings_until_expiry() {
    use gateway_admin::{
        model::client_keys::DeleteClientKey,
        ports::store::{ClientKeyStore, PLUGIN_OWNERSHIP, PLUGIN_TASK_BINDING},
    };
    use gateway_core::policy::ClientApiKeyId;
    use gateway_store::postgres::PgAdminClientKeyStore;

    let Some(f) = Fixture::new("provider_key_delete").await else {
        return;
    };
    configure_group(&f).await;
    let account = f.account("bound").await;
    let keys = PgAdminClientKeyStore::new(f.db.pool.clone());
    let ctx = context();
    let delete = || async {
        let results = keys
            .delete_client_keys(
                vec![DeleteClientKey {
                    id: ClientApiKeyId::new(KEY).unwrap(),
                }],
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        let gateway_admin::model::BatchResult::Completed(result) =
            results.into_iter().next().unwrap()
        else {
            panic!("the single key must be attempted");
        };
        result
    };
    let revision = f.store.load_instances().await.unwrap().config_revision;
    let instance = uuid::Uuid::parse_str(&f.owner.instance_id).unwrap();
    sqlx::query(
        "insert into plugin_client_api_key_resources(instance_id, resource_key, key_id)
         values ($1, 'managed', $2)",
    )
    .bind(instance)
    .bind(KEY)
    .execute(&f.db.pool)
    .await
    .unwrap();
    let error = delete().await.unwrap_err();
    assert_eq!(error.kind(), AdminStoreErrorKind::Conflict);
    assert_eq!(error.resource(), PLUGIN_OWNERSHIP);
    sqlx::query("delete from plugin_client_api_key_resources where key_id=$1")
        .bind(KEY)
        .execute(&f.db.pool)
        .await
        .unwrap();

    // 首次登记持有 Key 的外键锁，原行过期后重新登记只锁任务行
    for _ in 0..2 {
        let mut pending = f.db.pool.begin().await.unwrap();
        let blocker: i32 = sqlx::query_scalar(
            "insert into plugin_endpoint_accounts (
                 instance_id, client_api_key_id, task_digest, provider_account_id, expires_at
             ) values ($1, $2, $3, $4, now() + interval '1 hour')
             on conflict (instance_id, client_api_key_id, task_digest)
             do update set expires_at=excluded.expires_at
             where plugin_endpoint_accounts.expires_at <= now()
             returning pg_backend_pid()",
        )
        .bind(instance)
        .bind(KEY)
        .bind(&[1u8; 32][..])
        .bind(&account.account_id)
        .fetch_one(&mut *pending)
        .await
        .unwrap();
        let (result, ()) = tokio::join!(delete(), commit_when_blocking(&f, blocker, pending));
        let error = result.unwrap_err();
        assert_eq!(error.kind(), AdminStoreErrorKind::Conflict);
        assert_eq!(error.resource(), PLUGIN_TASK_BINDING);
        assert_eq!(
            f.store.load_instances().await.unwrap().config_revision,
            revision
        );
        let expired = sqlx::query(
            "update plugin_endpoint_accounts set expires_at=now() where client_api_key_id=$1",
        )
        .bind(KEY)
        .execute(&f.db.pool)
        .await
        .unwrap();
        assert_eq!(expired.rows_affected(), 1);
    }
    assert!(delete().await.unwrap().get() > revision.get());
    f.db.close().await;
}

#[tokio::test]
async fn duplicate_bind_waiting_for_recreation_checks_the_new_owner() {
    let Some(f) = Fixture::new("provider_task_recreation").await else {
        return;
    };
    configure_group(&f).await;
    let first = f.account("original").await.account_id;
    let second = f.account("replacement").await.account_id;
    let ttl = NonZeroU32::new(60).unwrap();
    f.store
        .bind_endpoint_account(&f.owner, KEY, "job", &first, ttl)
        .await
        .unwrap();

    // 旧行在重复确认的语句快照中仍可见，但唯一约束等待的是尚未提交的新行
    let mut pending = f.db.pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar(
        "with removed as (
            delete from plugin_endpoint_accounts returning instance_id,client_api_key_id,task_digest,expires_at
         )
         insert into plugin_endpoint_accounts (instance_id,client_api_key_id,task_digest,expires_at,provider_account_id)
         select instance_id,client_api_key_id,task_digest,expires_at,$1 from removed
         returning pg_backend_pid()",
    ).bind(&second).fetch_one(&mut *pending).await.unwrap();
    let (result, ()) = tokio::join!(
        f.store
            .bind_endpoint_account(&f.owner, KEY, "job", &first, ttl),
        commit_when_blocking(&f, blocker, pending)
    );
    assert!(result.is_err());
    assert_eq!(
        f.store
            .endpoint_account(&f.owner, KEY, "job")
            .await
            .unwrap()
            .unwrap()
            .account_id,
        second
    );
    f.db.close().await;
}
