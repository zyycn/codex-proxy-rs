//! 验证执行时的授权范围与发布状态

use super::{Fixture, context};
use crate::postgres::admin_account_store;
use gateway_admin::{
    model::{
        PageSize,
        plugin_provider::{ChangeProviderGroups, ProviderExecutionCheck},
        plugin_resources::GroupMembersChange,
        provider_credentials::PluginAccountListQuery,
    },
    ports::{plugin_resources::PluginResourceStore, plugins::PluginStore, store::AccountStore},
};
use gateway_core::account::{ProviderAccountId, ProviderAccountStore};
use gateway_store::postgres::{
    PgProviderAccountRepository, PgRuntimeSnapshotRepository, RuntimeSnapshotRepository,
};

pub(super) const GROUP: &str = "grp_22222222222222222222222222222222";
pub(super) const KEY: &str = "client-key-provider";

pub(super) async fn configure_group(f: &Fixture) {
    let pool = &f.db.pool;
    sqlx::query("insert into client_api_keys(id,name,key,enabled,max_concurrency,requests_per_minute,created_at,updated_at)
        values($1,'Key',$2,true,0,0,now(),now())").bind(KEY).bind(format!("sk_{}","a".repeat(43)))
        .execute(pool).await.unwrap();
    sqlx::query("insert into account_groups(id,name,enabled,created_at,updated_at,color) values($1,'Group',true,now(),now(),'#112233FF')")
        .bind(GROUP).execute(pool).await.unwrap();
    sqlx::query("insert into client_api_key_groups(client_api_key_id,account_group_id,created_at) values($1,$2,now())")
        .bind(KEY).bind(GROUP).execute(pool).await.unwrap();
    sqlx::query("insert into plugin_account_group_resources(instance_id,resource_key,group_id) values($1,'group',$2)")
        .bind(uuid::Uuid::parse_str(&f.owner.instance_id).unwrap()).bind(GROUP).execute(pool).await.unwrap();
}

#[tokio::test]
async fn clients_require_current_explicit_membership_and_model_access() {
    let Some(f) = Fixture::new("provider_access").await else {
        return;
    };
    let owner = &f.owner;
    let store = &f.store;
    let pool = &f.db.pool;
    let raw = f.account("one").await;
    configure_group(&f).await;
    let groups = store.list_provider_groups(owner).await.unwrap();
    assert_eq!(groups.iter().find(|g| g.id == GROUP).unwrap().key_count, 1);
    let change = |revision, groups| ChangeProviderGroups {
        account_id: raw.account_id.clone(),
        expected_revision: revision,
        group_ids: groups,
    };
    assert!(
        store
            .change_members(
                owner,
                GroupMembersChange {
                    resource_key: "group".into(),
                    add: vec![raw.account_id.clone()],
                    remove: vec![]
                },
                &context()
            )
            .await
            .is_err()
    );
    let account = store
        .change_provider_groups(owner, change(raw.revision, vec![GROUP.into()]), &context())
        .await
        .unwrap()
        .value;
    assert_eq!(account.group_ids, [GROUP]);
    assert!(
        store
            .change_provider_groups(owner, change(raw.revision, vec![]), &context())
            .await
            .is_err()
    );
    assert!(
        store
            .change_members(
                owner,
                GroupMembersChange {
                    resource_key: "group".into(),
                    add: vec![],
                    remove: vec![raw.account_id.clone()]
                },
                &context()
            )
            .await
            .is_err()
    );
    let check = ProviderExecutionCheck {
        account_id: account.account_id.clone(),
        credential_revision: account.credential_revision,
        client_key_id: KEY.into(),
        account_revision: account.revision,
        model_id: Some("chat".into()),
        provider_id: "p-test".into(),
        group_ids: account.group_ids.clone(),
        catalog_revision: 0,
        proxy_id: None,
    };
    store
        .authorize_provider_execution(owner, &check)
        .await
        .unwrap();
    let unidentified = ProviderExecutionCheck {
        model_id: None,
        ..check.clone()
    };
    store
        .authorize_provider_execution(owner, &unidentified)
        .await
        .unwrap();
    for stale in [
        ProviderExecutionCheck {
            group_ids: vec![],
            ..check.clone()
        },
        ProviderExecutionCheck {
            credential_revision: 2,
            ..check.clone()
        },
        ProviderExecutionCheck {
            provider_id: "p-foreign".into(),
            ..check.clone()
        },
        ProviderExecutionCheck {
            catalog_revision: 1,
            ..check.clone()
        },
        ProviderExecutionCheck {
            proxy_id: Some("other".into()),
            ..check.clone()
        },
    ] {
        assert!(
            store
                .authorize_provider_execution(owner, &stale)
                .await
                .is_err()
        );
    }
    sqlx::query("update account_groups set model_access_json=$1 where id=$2")
        .bind(serde_json::json!({"mode":"denylist","models":["chat"]}))
        .bind(GROUP)
        .execute(pool)
        .await
        .unwrap();
    assert!(
        store
            .authorize_provider_execution(owner, &check)
            .await
            .is_err()
    );
    // 无模型端点不能凭空绕过刚生效的分组拒绝列表
    assert!(
        store
            .authorize_provider_execution(owner, &unidentified)
            .await
            .is_err()
    );
    let other = ProviderExecutionCheck {
        model_id: Some("other".into()),
        ..check.clone()
    };
    store
        .authorize_provider_execution(owner, &other)
        .await
        .unwrap();
    sqlx::query("update account_groups set model_access_json=$1 where id=$2")
        .bind(serde_json::json!({"mode":"all","models":[]}))
        .bind(GROUP)
        .execute(pool)
        .await
        .unwrap();
    store
        .authorize_provider_execution(owner, &unidentified)
        .await
        .unwrap();
    sqlx::query("update provider_accounts set model_access_json=$1 where id=$2")
        .bind(serde_json::json!({"mode":"allowlist","models":["chat"]}))
        .bind(&account.account_id)
        .execute(pool)
        .await
        .unwrap();
    store
        .authorize_provider_execution(owner, &check)
        .await
        .unwrap();
    assert!(
        store
            .authorize_provider_execution(owner, &unidentified)
            .await
            .is_err()
    );
    sqlx::query("update provider_accounts set model_access_json=default where id=$1")
        .bind(&account.account_id)
        .execute(pool)
        .await
        .unwrap();
    store
        .authorize_provider_execution(owner, &unidentified)
        .await
        .unwrap();
    sqlx::query("delete from client_api_key_groups where client_api_key_id=$1")
        .bind(KEY)
        .execute(pool)
        .await
        .unwrap();
    assert!(
        store
            .authorize_provider_execution(owner, &other)
            .await
            .is_err()
    );
    assert!(
        store
            .authorize_provider_execution(owner, &unidentified)
            .await
            .is_err()
    );
    let cleared = store
        .change_provider_groups(owner, change(account.revision, vec![]), &context())
        .await
        .unwrap();
    assert!(cleared.value.group_ids.is_empty());
    assert_eq!(
        cleared.value.credential_revision,
        account.credential_revision
    );
    f.db.close().await;
}

#[tokio::test]
async fn builtin_account_ports_isolate_plugin_accounts_and_snapshot_hides_disabled_members() {
    let Some(f) = Fixture::new("provider_isolation").await else {
        return;
    };
    configure_group(&f).await;
    let account = f.account("one").await;
    let changed = f
        .store
        .change_provider_groups(
            &f.owner,
            ChangeProviderGroups {
                account_id: account.account_id.clone(),
                expected_revision: account.revision,
                group_ids: vec![GROUP.into()],
            },
            &context(),
        )
        .await
        .unwrap();
    let repo = PgRuntimeSnapshotRepository::new(f.db.pool.clone());
    let data = repo.load_runtime_snapshot().await.unwrap();
    assert_eq!(data.provider_accounts.len(), 1);
    assert_eq!(data.provider_accounts[0].id, account.account_id);
    assert_eq!(data.group_memberships.len(), 1);
    assert_eq!(data.group_memberships[0].account_id, account.account_id);
    let groups = gateway_store::postgres::PgAccountGroupRepository::new(
        f.db.pool.clone(),
        crate::postgres::observability_query_budget(),
    );
    let page = gateway_admin::ports::store::AccountGroupStore::list_account_groups(
        &groups,
        gateway_admin::model::account_groups::AccountGroupListQuery {
            page: 1,
            page_size: PageSize::new(20).unwrap(),
            search: None,
            enabled: None,
        },
    )
    .await
    .unwrap();
    let group = page.items.iter().find(|g| g.id.as_str() == GROUP).unwrap();
    assert_eq!(group.member_count, 0);
    assert_eq!(group.plugin_member_count, 1);
    assert!(group.provider_counts.is_empty());
    let builtin = PgProviderAccountRepository::new(f.db.pool.clone());
    assert!(builtin.list_accounts().await.unwrap().is_empty());
    let admin = admin_account_store(&f.db.pool);
    assert!(
        admin
            .load_credential_for_plugin(&ProviderAccountId::new(&account.account_id).unwrap())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        admin
            .list_plugin_accounts(PluginAccountListQuery {
                provider_kind: None,
                cursor: None,
                limit: PageSize::new(1).unwrap()
            })
            .await
            .unwrap()
            .accounts
            .is_empty()
    );
    let mut instance = f.instance;
    instance.enabled = false;
    f.store
        .save_instance(instance, changed.revision.unwrap(), &context())
        .await
        .unwrap();
    let data = repo.load_runtime_snapshot().await.unwrap();
    assert!(data.provider_accounts.is_empty());
    assert!(data.group_memberships.is_empty());
    f.db.close().await;
}
