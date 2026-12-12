//! 验证管理能力的功能绑定约束

use gateway_admin::model::plugins::instances::PluginCapabilityBinding;
use gateway_admin::model::plugins::instances::PluginFailurePolicy;
use gateway_admin::ports::plugins::PluginPreparation;
use gateway_plugin_sdk::Capability;
use gateway_plugin_sdk::Contributions;
use gateway_plugin_sdk::Stage;

#[tokio::test]
async fn management_rejects_capability_bindings_even_when_disabled() {
    let (_cache, store, runtime) =
        super::setup_with_contributions(Contributions::from([crate::support::contribution(
            Capability::Management,
            vec![Stage::Management],
            Vec::new(),
            Vec::new(),
        )]))
        .await;
    let mut instance = store.snapshot.lock().unwrap().instances[0].clone();
    for enabled in [true, false] {
        instance.enabled = enabled;
        assert!(runtime.validate(instance.clone()).await.is_ok());
        let mut bound = instance.clone();
        bound.bindings.push(PluginCapabilityBinding {
            contribution: "test.example.management".into(),
            stage: "management".into(),
            order: 0,
            failure_policy: PluginFailurePolicy::Reject,
            client_key_ids: vec![],
            account_group_ids: vec![],
            provider_ids: vec![],
            models: vec![],
            event: None,
            identity_bindings: vec![],
        });
        assert!(runtime.validate(bound).await.is_err());
    }
}
