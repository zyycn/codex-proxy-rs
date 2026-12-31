//! 删除平台的影响按实例计数，停用后仍能查到授权和间接别名

use super::{
    Fixture, context,
    execution::{GROUP, configure_group},
};
use gateway_admin::{
    model::{plugin_provider::ChangeProviderGroups, plugins::catalog::PluginViewScope},
    ports::{plugin_resources::PluginResourceStore, plugins::PluginStore},
};

#[tokio::test]
async fn disabled_platform_retains_exact_account_membership_and_alias_impact() {
    let Some(f) = Fixture::new("provider_impact").await else {
        return;
    };
    let account = f.account("first").await;
    f.account("second").await;
    configure_group(&f).await;
    f.store
        .change_provider_groups(
            &f.owner,
            ChangeProviderGroups {
                account_id: account.account_id,
                expected_revision: account.revision,
                group_ids: vec![GROUP.into()],
            },
            &context(),
        )
        .await
        .unwrap();
    sqlx::query("update runtime_settings set model_mappings_json=$1 where id=1")
        .bind(serde_json::json!({"direct":"p-test/chat","other":"p-testing/chat","chain":"direct"}))
        .execute(&f.db.pool)
        .await
        .unwrap();
    let snapshot = f.store.load_instances().await.unwrap();
    let mut instance = snapshot.instances[0].clone();
    instance.enabled = false;
    f.store
        .save_instance(instance, snapshot.config_revision, &context())
        .await
        .unwrap();
    let inventory = f
        .store
        .load_plugin_inventory(PluginViewScope::Instances)
        .await
        .unwrap();
    let impact = &inventory.provider_impacts[&f.owner.instance_id];
    assert_eq!(impact.account_count, 2);
    assert_eq!(impact.group_membership_count, 1);
    assert_eq!(impact.active_request_count, 0);
    assert_eq!(impact.aliases, ["chain", "direct"]);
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
    let inventory = f
        .store
        .load_plugin_inventory(PluginViewScope::Instances)
        .await
        .unwrap();
    assert_eq!(inventory.provider_impacts[id].active_request_count, 1);
    assert!(
        f.store
            .delete_instance(id, disabled.config_revision, &context())
            .await
            .is_err()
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
