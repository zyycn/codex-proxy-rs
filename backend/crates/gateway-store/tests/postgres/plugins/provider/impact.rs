//! 停用和删除实例时保留共享资源，跨节点仍有请求时完整保留实例

use super::{
    Fixture, context,
    execution::{GROUP, KEY, configure_group},
};
use gateway_admin::{
    model::{plugin_provider::ChangeProviderGroups, plugins::catalog::PluginViewScope},
    ports::{
        plugin_resources::PluginResourceStore, plugins::PluginStore, store::AdminStoreErrorKind,
    },
};

#[tokio::test]
async fn disabling_preserves_ownership_and_removal_only_clears_the_instances_resources() {
    let Some(f) = Fixture::new("provider_removal").await else {
        return;
    };
    let account = f.account("first").await;
    let second = f.account("second").await;
    configure_group(&f).await;
    f.store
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
    let mappings =
        serde_json::json!({"direct":"p-test/chat","other":"p-testing/chat","chain":"direct"});
    sqlx::query("update runtime_settings set model_mappings_json=$1 where id=1")
        .bind(&mappings)
        .execute(&f.db.pool)
        .await
        .unwrap();
    let snapshot = f.store.load_instances().await.unwrap();
    let mut instance = snapshot.instances[0].clone();
    instance.enabled = false;
    let disabled = f
        .store
        .save_instance(instance, snapshot.config_revision, &context())
        .await
        .unwrap();
    let inventory = f
        .store
        .load_plugin_inventory(PluginViewScope::Instances)
        .await
        .unwrap();
    let [instance] = inventory.snapshot.instances.as_slice() else {
        panic!("expected one disabled instance")
    };
    assert!(!instance.enabled);
    assert_eq!(instance.revision, disabled.instance.revision);
    // 即使当前实例已停用，旧快照也没有权限删除这次新提交的配置
    let stale = f
        .store
        .delete_instance(&instance.id, snapshot.config_revision, &context())
        .await
        .unwrap_err();
    assert_eq!(stale.kind(), AdminStoreErrorKind::Conflict);
    let accounts = f
        .store
        .provider_snapshot(&instance.id)
        .await
        .unwrap()
        .account_ids;
    assert_eq!(accounts.len(), 2);
    assert!(accounts.contains(&account.account_id) && accounts.contains(&second.account_id));
    let references = || {
        sqlx::query_as::<_, (bool, bool, serde_json::Value)>(
            "select exists(select 1 from account_group_accounts
                            where account_group_id=$1 and provider_account_id=$2),
                    exists(select 1 from client_api_key_groups
                            where account_group_id=$1 and client_api_key_id=$3),
                    model_mappings_json from runtime_settings where id=1",
        )
        .bind(GROUP)
        .bind(&account.account_id)
        .bind(KEY)
        .fetch_one(&f.db.pool)
    };
    assert_eq!(references().await.unwrap(), (true, true, mappings.clone()));
    f.store
        .delete_instance(&instance.id, disabled.config_revision, &context())
        .await
        .unwrap();
    assert!(
        f.store
            .provider_snapshot(&instance.id)
            .await
            .unwrap()
            .account_ids
            .is_empty()
    );
    assert_eq!(references().await.unwrap(), (false, true, mappings));
    f.db.close().await;
}

#[tokio::test]
async fn removal_waits_for_other_nodes_live_requests_only_on_this_platform() {
    let Some(f) = Fixture::new("provider_drain").await else {
        return;
    };
    let account = f.account("first").await;
    // 另一节点已登记尝试，当前节点没有对应 RPC，另一个同前缀平台也在生成
    sqlx::query(
        "with inserted as (
            insert into model_requests(id, client_api_key_ref, operation, client_transport,
                started_at, provider_kind, requested_model_id, request_observation_json)
            select 'req_'||kind,'test_key','responses','http_sse',now(),kind,kind||'/chat',
                jsonb_build_object(
                    'request', jsonb_build_object('configRevision',1,'protocol','openai',
                        'endpoint','/v1/responses','compact',false),
                    'routing', jsonb_build_object('scope','all','groupRefs','[]'::jsonb,
                        'groupNamesSnapshot','[]'::jsonb))
              from unnest(array['p-test','p-testing']) kind returning id
        ) insert into model_request_leases(request_id,lease_expires_at)
          select id,now()+interval '1 minute' from inserted",
    )
    .execute(&f.db.pool)
    .await
    .unwrap();
    let snapshot = f.store.load_instances().await.unwrap();
    let mut instance = snapshot.instances[0].clone();
    instance.enabled = false;
    let disabled = f
        .store
        .save_instance(instance, snapshot.config_revision, &context())
        .await
        .unwrap();
    let id = &f.owner.instance_id;
    let error = f
        .store
        .delete_instance(id, disabled.config_revision, &context())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), AdminStoreErrorKind::Conflict);
    assert_eq!(
        f.store.load_instances().await.unwrap().config_revision,
        disabled.config_revision
    );
    assert_eq!(
        f.store.provider_snapshot(id).await.unwrap().account_ids,
        [account.account_id]
    );
    sqlx::query(
        "update model_request_leases set lease_expires_at=now()-interval '1 second'
                 where request_id='req_p-test'",
    )
    .execute(&f.db.pool)
    .await
    .unwrap();
    f.store
        .delete_instance(id, disabled.config_revision, &context())
        .await
        .unwrap();
    f.db.close().await;
}
