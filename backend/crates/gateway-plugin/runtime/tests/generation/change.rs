//! 验证同一配置操作的制品复用、独立校验和真实提交发布

use std::sync::Arc;

use gateway_admin::{
    model::{AdminErrorKind, plugins::instances::ConfigurePluginInstance},
    ports::plugins::PluginPreparation,
};
use serde_json::json;
use sha2::{Digest as _, Sha256};

use crate::support::environment::{Environment, mutation};

#[tokio::test]
async fn checked_package_is_scoped_to_the_change_and_rechecks_instance_authority() {
    let (cache, store, runtime) = super::setup().await;
    let mut snapshot = store.snapshot.lock().unwrap().clone();
    let target = &mut snapshot.instances[0];
    // 只通过冷兼容检查交付这份包，后续任一步回读 Store 都会失败
    let archive = &crate::support::package_with_contributions_for_id(
        crate::support::worker(),
        "example.staged",
        Default::default(),
    );
    target.artifact_sha256 = hex::encode(Sha256::digest(archive));
    assert!(!store.artifacts.contains_key(&target.artifact_sha256));
    let mut change = runtime.configuration_change(&target.artifact_sha256);
    assert_eq!(
        change
            .compatibility_warning(Arc::clone(archive))
            .await
            .unwrap(),
        None
    );
    assert_eq!(Arc::strong_count(archive), 2);
    change.validate(target.clone()).await.unwrap();
    assert_eq!(Arc::strong_count(archive), 2);
    let mut unrelated = target.clone();
    unrelated.artifact_sha256 = "0".repeat(64);
    assert!(change.validate(unrelated).await.is_err());
    target.trusted_process = false;
    assert!(change.validate(target.clone()).await.is_err());
    assert!(change.prepare(snapshot.clone(), None).await.is_err());
    assert_eq!(std::fs::read_dir(cache.path()).unwrap().count(), 0);

    snapshot.instances[0].trusted_process = true;
    let markers = tempfile::tempdir().unwrap();
    let marker = markers.path().join("started");
    let gate = markers.path().join("gate");
    snapshot.instances[0].configuration = json!({"startup_marker":marker, "startup_gate":gate});
    let release = async {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !marker.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        // 等握手时只有测试和变更持有归档，启动复用同一校验结果
        assert_eq!(Arc::strong_count(archive), 2);
        std::fs::write(&gate, []).unwrap();
    };
    let (prepared, ()) = tokio::join!(change.prepare(snapshot, None), release);
    let prepared = prepared.unwrap();
    drop(change);
    assert_eq!(Arc::strong_count(archive), 1);
    assert!(prepared.is_ready());
    drop(prepared);
    super::wait_until_empty(cache.path()).await;
}

#[tokio::test]
async fn staging_budget_allows_independent_validation_without_pin_or_wait() {
    let (_cache, store, runtime) = super::setup().await;
    let instance = store.snapshot.lock().unwrap().instances[0].clone();
    let digest = &instance.artifact_sha256;
    let archive = &store.artifacts[digest].archive;
    let mut first = runtime.configuration_change(digest);
    let mut second = runtime.configuration_change(digest);
    let mut third = runtime.configuration_change(digest);
    first.validate(instance.clone()).await.unwrap();
    second.validate(instance.clone()).await.unwrap();
    assert_eq!(Arc::strong_count(archive), 3);
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        third.validate(instance.clone()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(Arc::strong_count(archive), 3);
    drop(first);
    assert_eq!(Arc::strong_count(archive), 2);
    third.validate(instance.clone()).await.unwrap();
    assert_eq!(Arc::strong_count(archive), 3);
    drop((second, third));
    assert_eq!(Arc::strong_count(archive), 1);
}

#[tokio::test]
async fn enabled_configuration_changes_publish_each_revision_once_and_reject_stale_edits() {
    let Some(environment) = Environment::create().await else {
        return;
    };
    let (runtime, core) = environment.plugin(json!({})).await;
    let admin = environment.bind_admin_accounts(&runtime, &core).await;
    let services = admin.services();
    let store = environment.store.admin_ports().plugins();
    let mut instance = store.load_instances().await.unwrap().instances.remove(0);
    let marker = environment.directory.path().join("change-starts");
    let retained = core.snapshots().acquire().unwrap();
    for step in 1..=2 {
        let input = || ConfigurePluginInstance {
            compatibility_confirmation: None,
            creation_id: None,
            expected_revision: Some(instance.revision.get()),
            replace_instances: vec![],
            name: instance.name.clone(),
            artifact_sha256: instance.artifact_sha256.clone(),
            enabled: true,
            configuration: json!({"step": step, "startup_marker": marker}),
            secrets: Default::default(),
            bindings: instance.bindings.clone(),
        };
        let changed = services
            .plugins()
            .configure_instance(Some(&instance.id), input(), &mutation())
            .await
            .unwrap();
        let current = store.load_instances().await.unwrap();
        assert_eq!(current.config_revision, changed.config_revision);
        assert_eq!(current.instances[0].configuration, input().configuration);
        assert_eq!(
            current.instances[0].artifact_sha256,
            instance.artifact_sha256
        );
        assert_eq!(
            core.snapshots().acquire().unwrap().revision().get(),
            changed.config_revision.get()
        );
        let stale = services
            .plugins()
            .configure_instance(Some(&instance.id), input(), &mutation())
            .await
            .err()
            .unwrap();
        assert_eq!(stale.kind(), AdminErrorKind::Conflict);
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().lines().count(),
            step
        );
        instance = changed.instance;
    }
    assert!(retained.extensions().unwrap().is_ready());
    drop(retained);
    runtime.shutdown().await;
    environment.close().await;
}
