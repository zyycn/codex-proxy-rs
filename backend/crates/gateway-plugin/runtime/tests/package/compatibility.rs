//! 验证宿主兼容性声明与静态制品检查的协议版本约束

use gateway_admin::{
    model::plugins::PluginHostCompatibility, ports::plugins::PluginPackageInspector as _,
};
use gateway_plugin_runtime::{PackageInspector, PackageLimits};
use gateway_plugin_sdk::{Capability, Contributions, Stage};
use sha2::{Digest as _, Sha256};

#[tokio::test]
#[ignore = "需要本地正式版标签和历史 Cargo 缓存，显式编译并执行历史插件"]
async fn historical_plugin_packages() {
    use crate::support::history::Release;
    use gateway_plugin_runtime::{PackageError, ValidatedPackage};
    use gateway_plugin_sdk::ManifestError;

    let work = tempfile::tempdir().unwrap();
    let target = work.path().join("target");
    let inspector = PackageInspector::new(PackageLimits::default(), semver::Version::new(1, 0, 0));
    let old_rpc = Release {
        version: "3.69.0",
        commit: "3f2c02fc5a213060ff8fb18527b1d1242b3cde1c",
    };
    let source = work.path().join(old_rpc.version);
    old_rpc.extract(&source);
    let (archive, digest) = old_rpc.package(&source, &target, false);
    // v3.69.0 使用同一清单格式和管理能力，仅 RPC 7 已不兼容
    assert!(matches!(
        ValidatedPackage::read(archive, Some(&digest), PackageLimits::default()),
        Err(PackageError::Manifest(ManifestError::Incompatible))
    ));

    for release in [
        Release {
            version: "3.70.0",
            commit: "e110812fe1b6726459ce709ec11e7cb4f59c9643",
        },
        Release {
            version: "3.71.0",
            commit: "8f13e01dc723aa819475e921c8bc2655e00089af",
        },
    ] {
        let source = work.path().join(release.version);
        release.extract(&source);
        let (archive, digest) = release.package(&source, &target, false);
        let artifact = inspector
            .inspect(archive.clone(), Some(digest.clone()))
            .await
            .unwrap();
        assert_eq!(artifact.metadata.version, release.version);
        assert!(
            inspector
                .compatibility_warning(archive, digest)
                .await
                .unwrap()
                .is_none()
        );
        exercise_management(artifact).await;

        // 同版 RPC 9 下加入真实旧能力，仍可检查制品，但不能静默承诺兼容
        let (archive, digest) = release.package(&source, &target, true);
        let warning = inspector
            .compatibility_warning(archive, digest)
            .await
            .unwrap()
            .unwrap();
        assert!(warning.contains("scheduler v4"), "{warning}");
    }
}

async fn exercise_management(artifact: gateway_admin::model::plugins::InspectedPluginArtifact) {
    use gateway_admin::{
        model::plugins::management::PluginManagementRequest,
        ports::{plugin_management::PluginManagement, plugins::PluginPreparation},
    };

    let (_cache, store, runtime) =
        crate::generation::setup_with_artifact(artifact, Default::default(), Default::default());
    let snapshot = store.snapshot.lock().unwrap().clone();
    let generation = runtime.prepare(snapshot).await.unwrap();
    let view = runtime.views(&generation).await.unwrap().remove(0);
    let payload = b"history\0\xff";
    let response = runtime
        .handle(
            &generation,
            &view.target,
            PluginManagementRequest {
                request_context: None,
                headers: Vec::new(),
                method: "POST".into(),
                path: "echo".into(),
                query: String::new(),
                content_type: Some("application/octet-stream".into()),
                body: payload.to_vec(),
                request_id: "history-echo".into(),
            },
        )
        .await
        .unwrap();
    drop(generation);
    runtime.shutdown().await;
    assert_eq!(response.status, 200);
    assert_eq!(response.content_type, "application/octet-stream");
    assert_eq!(response.body.as_ref(), payload);
}

#[test]
fn host_compatibility_only_advertises_known_contracts() {
    let compatibility: PluginHostCompatibility =
        serde_json::from_str(include_str!("../../plugin-host-compatibility.json"))
            .expect("compatibility JSON");
    assert!(compatibility.is_valid());

    assert_eq!(
        compatibility.manifest_schema_versions,
        [gateway_plugin_sdk::MANIFEST_VERSION]
    );
    assert_eq!(
        compatibility.protocol_versions,
        [gateway_plugin_sdk::PROTOCOL_VERSION]
    );
    for entry in &compatibility.capabilities {
        let capability: Capability = serde_json::from_value(entry.capability.clone().into())
            .expect("host capability is understood by the SDK");
        assert_eq!(entry.capability, capability.identifier());
        for version in &entry.versions {
            assert!(
                capability.contract_versions().contains(version),
                "unknown contract {} v{version}",
                entry.capability
            );
        }
    }
}

#[tokio::test]
async fn package_inspector_returns_static_requirements_without_starting_the_plugin() {
    let archive = crate::support::package_with_contributions(
        b"not-an-executable",
        Contributions::from([crate::support::contribution(
            Capability::Middleware,
            vec![Stage::Request],
            vec!["openai".into()],
            vec!["openai".into()],
        )]),
    );
    let digest = hex::encode(Sha256::digest(archive.as_ref()));
    let inspector = PackageInspector::new(PackageLimits::default(), semver::Version::new(3, 13, 0));

    let requirements = inspector
        .compatibility(archive, digest)
        .await
        .expect("compatibility requirements");
    assert_eq!(requirements.host_version, ">=1.0.0, <2.0.0");
    assert_eq!(
        requirements.manifest_schema_version,
        gateway_plugin_sdk::MANIFEST_VERSION
    );
    assert_eq!(
        requirements.protocol_version,
        gateway_plugin_sdk::PROTOCOL_VERSION
    );
    assert_eq!(requirements.capabilities, vec![("middleware".into(), 7)]);
}

#[tokio::test]
async fn retired_contracts_remain_loadable_with_compatibility_warnings() {
    for legacy in [false, true] {
        let mut middleware = crate::support::contribution(
            Capability::Middleware,
            vec![Stage::Request],
            vec!["openai".into()],
            vec!["openai".into()],
        );
        let mut upstream = crate::support::contribution(
            Capability::UpstreamAdapter,
            vec![Stage::Upstream],
            vec!["openai".into()],
            vec!["openai".into()],
        );
        let mut catalog = crate::support::contribution(
            Capability::ModelCatalog,
            vec![Stage::Registration],
            vec![],
            vec![],
        );
        let mut scheduler = crate::support::contribution(
            Capability::Scheduler,
            vec![Stage::Scheduling],
            vec![],
            vec![],
        );
        if legacy {
            middleware.1.version = 3;
            upstream.1.version = 1;
            catalog.1.version = 1;
            scheduler.1.version = 5;
        }
        let archive = crate::support::package_with_contributions(
            b"not-an-executable",
            Contributions::from([middleware, upstream, catalog, scheduler]),
        );
        let inspector =
            PackageInspector::new(PackageLimits::default(), semver::Version::new(1, 0, 0));
        let artifact = inspector.inspect(archive.clone(), None).await.unwrap();
        let notices = inspector.api_deprecations(&artifact.metadata).unwrap();
        assert!(notices.is_empty());
        let warning = inspector
            .compatibility_warning(archive, artifact.metadata.sha256)
            .await
            .unwrap();
        if legacy {
            let warning = warning.expect("retired contracts must remain visible");
            assert!(warning.contains("middleware v3"));
            assert!(warning.contains("upstream_adapter v1"));
            assert!(warning.contains("model_catalog v1"));
            assert!(warning.contains("scheduler v5"));
        } else {
            assert!(warning.is_none());
        }
    }
}

#[tokio::test]
async fn host_and_capability_version_mismatches_are_warnings_only() {
    let mut declaration = crate::support::contribution(
        Capability::Middleware,
        vec![Stage::Request],
        vec!["openai".into()],
        vec!["openai".into()],
    );
    declaration.1.version = 99;
    let archive =
        crate::support::package_with_contributions(b"fixture", Contributions::from([declaration]));
    let inspector = PackageInspector::new(PackageLimits::default(), semver::Version::new(3, 19, 0));
    let artifact = inspector.inspect(archive.clone(), None).await.unwrap();
    let warning = inspector
        .compatibility_warning(archive, artifact.metadata.sha256)
        .await
        .unwrap()
        .unwrap();
    assert!(warning.contains("middleware v99"));
    assert!(warning.contains("3.19.0"));
}

#[tokio::test]
async fn compatibility_warning_rejects_invalid_packages_and_digest_mismatches() {
    let inspector = PackageInspector::new(PackageLimits::default(), semver::Version::new(1, 0, 0));
    let archive = crate::support::package_with_contributions(b"fixture", Contributions::new());
    let error = inspector
        .compatibility_warning(archive, "0".repeat(64))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), gateway_admin::model::AdminErrorKind::Invalid);
    let invalid: std::sync::Arc<[u8]> = b"invalid archive".as_slice().into();
    let digest = hex::encode(Sha256::digest(invalid.as_ref()));
    let error = inspector
        .compatibility_warning(invalid, digest)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), gateway_admin::model::AdminErrorKind::Invalid);
}

#[tokio::test]
async fn runtime_and_update_preflight_compare_only_declared_contracts() {
    let host: PluginHostCompatibility =
        serde_json::from_str(include_str!("../../plugin-host-compatibility.json")).unwrap();
    for capability_version in [7, 6] {
        let mut contribution =
            crate::support::contribution(Capability::Middleware, vec![Stage::Http], vec![], vec![]);
        contribution.1.version = capability_version;
        let archive = crate::support::package_with_contributions(
            b"not-an-executable",
            Contributions::from([contribution]),
        );
        let digest = hex::encode(Sha256::digest(&archive));
        for version in ["1.0.0", "3.0.0"] {
            let version = semver::Version::parse(version).unwrap();
            let inspector = PackageInspector::new(PackageLimits::default(), version.clone());
            let requirements = inspector
                .compatibility(archive.clone(), digest.clone())
                .await
                .unwrap();
            let reasons = host.incompatibilities(&requirements, &version);
            assert_eq!(
                inspector
                    .compatibility_warning(archive.clone(), digest.clone())
                    .await
                    .unwrap(),
                (!reasons.is_empty()).then(|| reasons.join("，"))
            );
            assert_eq!(
                reasons.len(),
                usize::from(capability_version != 7) + usize::from(version.major != 1)
            );
            let mut unsupported = requirements;
            unsupported.manifest_schema_version = 999;
            unsupported.protocol_version = 999;
            assert_eq!(
                host.incompatibilities(&unsupported, &version).len(),
                reasons.len() + 2
            );
        }
    }
}
