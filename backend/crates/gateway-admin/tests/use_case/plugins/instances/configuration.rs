//! 实例敏感配置的逐字段更新、版本基准与提交隔离测试

use super::*;
use secrecy::ExposeSecret;

fn secret_values(instance: &PluginInstance) -> serde_json::Value {
    serde_json::Value::Object(
        instance
            .secrets
            .iter()
            .map(|(name, value)| (name.clone(), json!(value.expose_secret())))
            .collect(),
    )
}

#[tokio::test]
async fn secret_changes_apply_to_current_or_target_version_configuration() {
    for (target, saved_version) in [
        (OLD_ARTIFACT, false),
        (NEW_ARTIFACT, false),
        (NEW_ARTIFACT, true),
    ] {
        let token = if saved_version {
            "saved-token"
        } else {
            "current-token"
        };
        let untouched = if saved_version {
            "saved-value"
        } else {
            "current-value"
        };
        for (changes, expected) in [
            (json!({}), json!({"token":token,"untouched":untouched})),
            (
                json!({"adminKey":"new-key"}),
                json!({"token":token,"untouched":untouched,"adminKey":"new-key"}),
            ),
            (
                json!({"token":"new-token"}),
                json!({"token":"new-token","untouched":untouched}),
            ),
            (json!({"token":null}), json!({"untouched":untouched})),
            (
                json!({"token":null,"adminKey":"new-key","absent":null}),
                json!({"untouched":untouched,"adminKey":"new-key"}),
            ),
        ] {
            let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
            {
                let mut data = fixture.data.lock().unwrap();
                data.snapshot.instances[0].secrets = BTreeMap::from([
                    ("token".into(), "current-token".into()),
                    ("untouched".into(), "current-value".into()),
                ]);
                if saved_version {
                    data.history.get_mut(NEW_ARTIFACT).unwrap().secrets = BTreeMap::from([
                        ("token".into(), "saved-token".into()),
                        ("untouched".into(), "saved-value".into()),
                    ]);
                } else {
                    data.history.clear();
                }
            }
            let before = fixture.snapshot();
            let mut request = input();
            request.artifact_sha256 = target.into();
            request.expected_revision = Some(10);
            request.secrets = serde_json::from_value(changes).unwrap();
            let result = service(fixture.clone(), Arc::new(Published::default()))
                .configure_instance(Some(&before.instances[0].id), request, &context())
                .await
                .unwrap();
            assert_eq!(secret_values(&result.instance), expected);
            assert_eq!(secret_values(&fixture.snapshot().instances[0]), expected);
        }
    }
}

#[tokio::test]
async fn failed_secret_changes_leave_saved_values_unchanged() {
    for failure in ["stale", "preparation", "size"] {
        let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
        fixture.data.lock().unwrap().snapshot.instances[0].secrets =
            BTreeMap::from([("token".into(), "saved-token".into())]);
        let before = fixture.snapshot();
        let mut request = input();
        request.artifact_sha256 = OLD_ARTIFACT.into();
        request.expected_revision = Some(if failure == "stale" { 9 } else { 10 });
        request.secrets = BTreeMap::from([
            ("token".into(), None),
            (
                "adminKey".into(),
                Some(
                    if failure == "size" {
                        "x".repeat(8193)
                    } else {
                        "new-key".into()
                    }
                    .into(),
                ),
            ),
        ]);
        fixture.data.lock().unwrap().fail_preparation = failure == "preparation";
        let result = service(fixture.clone(), Arc::new(Published::default()))
            .configure_instance(Some(&before.instances[0].id), request, &context())
            .await;
        assert!(result.is_err(), "{failure} must reject the update");
        assert_eq!(
            secret_values(&fixture.snapshot().instances[0]),
            secret_values(&before.instances[0])
        );
        assert!(fixture.data.lock().unwrap().saves.is_empty());
    }
}

fn enable_platform(artifact: &mut InstalledPluginArtifact) {
    let mut declaration = artifact.metadata.contributes.remove("middleware").unwrap();
    declaration.id = format!("{}.provider", artifact.metadata.plugin_id);
    declaration.stages = vec!["registration".into()];
    artifact
        .metadata
        .contributes
        .insert("provider".into(), declaration);
}

fn platform_fixture() -> Arc<LifecycleFixture> {
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    {
        let mut data = fixture.data.lock().unwrap();
        data.artifacts.iter_mut().for_each(enable_platform);
        data.snapshot.instances[0].configuration = json!({"provider_id":"p-team-a"});
    }
    fixture
}

fn platform_request(id: &str) -> ConfigurePluginInstance {
    ConfigurePluginInstance {
        artifact_sha256: OLD_ARTIFACT.into(),
        configuration: json!({"provider_id":id}),
        ..input()
    }
}

#[tokio::test]
async fn provider_instances_coexist_across_upgrades_and_only_explicit_replacements_stop() {
    use gateway_admin::model::{PageSize, plugins::catalog::PluginCatalogStatus as Status};
    let fixture = platform_fixture();
    let old = fixture.snapshot().instances[0].clone();
    let service = service(fixture.clone(), Arc::new(Published::default()));
    let second = service
        .configure_instance(None, platform_request("p-team-b"), &context())
        .await
        .unwrap()
        .instance;
    let mut version = platform_request("p-team-b");
    version.expected_revision = Some(second.revision.get());
    version.artifact_sha256 = NEW_ARTIFACT.into();
    service
        .configure_instance(Some(&second.id), version, &context())
        .await
        .unwrap();
    let page = service
        .catalog(1, PageSize::new(10).unwrap(), "", None)
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert!(!page.items[0].multiple_enabled);
    assert!(page.items[0].status != Status::Failed);
    let detail = service
        .plugin_detail("test.lifecycle")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(detail.configurations.len(), 2);
    assert!(
        detail
            .configurations
            .iter()
            .all(|view| view.instance.enabled)
    );

    let mut replacement = platform_request("p-team-c");
    replacement
        .replace_instances
        .push(PluginInstanceReplacement {
            id: old.id.clone(),
            expected_revision: old.revision.get(),
        });
    let third = service
        .configure_instance(None, replacement, &context())
        .await
        .unwrap()
        .instance;
    let data = fixture.data.lock().unwrap();
    for snapshot in [data.prepared_snapshots.last().unwrap(), &data.snapshot] {
        let enabled = |id: &str| {
            snapshot
                .instances
                .iter()
                .find(|item| item.id == id)
                .unwrap()
                .enabled
        };
        assert!(!enabled(&old.id));
        assert!(enabled(&second.id));
        assert!(enabled(&third.id));
    }
}

#[tokio::test]
async fn platform_identity_cannot_be_claimed_by_replacement_or_renamed_in_place() {
    let fixture = platform_fixture();
    let service = service(fixture.clone(), Arc::new(Published::default()));
    let current = fixture.snapshot().instances[0].clone();
    let mut replacement = platform_request("p-team-a");
    replacement
        .replace_instances
        .push(PluginInstanceReplacement {
            id: current.id.clone(),
            expected_revision: 10,
        });
    for (target, request, kind) in [
        (None, platform_request("p-team-a"), AdminErrorKind::Conflict),
        (None, replacement, AdminErrorKind::Conflict),
        (
            Some(current.id.as_str()),
            platform_request("p-team-b"),
            AdminErrorKind::Conflict,
        ),
        (None, platform_request("openai"), AdminErrorKind::Invalid),
    ] {
        let result = service
            .configure_instance(target, request, &context())
            .await;
        assert!(matches!(result, Err(error) if error.kind()==kind));
    }
    let data = fixture.data.lock().unwrap();
    assert!(data.saves.is_empty());
    assert!(data.prepared_snapshots.is_empty());
}

#[tokio::test]
async fn arbitrary_configuration_cannot_bypass_single_instance_for_non_provider_artifacts() {
    for (previous, target) in [(false, false), (true, false), (false, true)] {
        let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
        {
            let mut data = fixture.data.lock().unwrap();
            data.snapshot.instances[0].configuration = json!({"provider_id":"p-team-a"});
            if previous {
                enable_platform(&mut data.artifacts[0]);
            }
            if target {
                enable_platform(&mut data.artifacts[1]);
            }
        }
        let service = service(fixture.clone(), Arc::new(Published::default()));
        let mut request = platform_request("p-team-b");
        request.artifact_sha256 = NEW_ARTIFACT.into();
        let result = service.configure_instance(None, request, &context()).await;
        assert!(matches!(result,Err(error) if error.kind()==AdminErrorKind::Conflict));
        assert!(fixture.data.lock().unwrap().saves.is_empty());
    }
}

#[tokio::test]
async fn uninstall_checks_all_versions_before_disabling_and_deletes_only_confirmed_resources() {
    use gateway_admin::model::plugins::instances::{UninstallInstance, UninstallPlugin};
    let fixture = LifecycleFixture::new(MigrationBehavior::Succeed);
    let svc = service(fixture.clone(), Arc::new(Published::default()));
    let instance = fixture.snapshot().instances.remove(0);
    let command = || UninstallPlugin {
        plugin_id: "test.lifecycle".into(),
        artifacts: vec![OLD_ARTIFACT.into(), NEW_ARTIFACT.into()],
        instances: vec![UninstallInstance {
            id: instance.id.clone(),
            artifact_sha256: instance.artifact_sha256.clone(),
            revision: instance.revision,
        }],
    };
    let mut stale = command();
    stale.instances[0].revision = revision(9);
    let mut missing = command();
    missing.artifacts.pop();
    let mut changed = command();
    changed.instances.clear();
    for invalid in [stale, missing, changed] {
        let e = svc.uninstall(invalid, &context()).await.unwrap_err();
        assert_eq!(e.kind(), AdminErrorKind::Conflict);
        assert!(fixture.data.lock().unwrap().saves.is_empty());
    }
    svc.uninstall(command(), &context()).await.unwrap();
    let data = fixture.data.lock().unwrap();
    assert_eq!(data.saves.len(), 1);
    assert!(!data.saves[0].enabled);
    assert!(data.snapshot.instances.is_empty());
    assert!(data.artifacts.is_empty());
}
