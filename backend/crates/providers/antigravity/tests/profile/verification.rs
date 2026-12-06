//! 缓存恢复保留事实时间，制品、目标或缓存变化不能借用旧核验结果

use crate::{
    profile::{
        ClientProfile, ReleaseService, Selection, artifact::Release, dashboard, default_profile,
        verification::VerificationCache,
    },
    support::profile::cache,
};
use gateway_admin::model::observability::DesktopReleaseStatus;
use gateway_core::{provider_ports::ProviderArtifactProfile, routing::ProviderKind};
use std::sync::atomic::Ordering;

fn provider() -> ProviderKind {
    ProviderKind::new("antigravity").unwrap()
}
fn fixture_release(server: &wiremock::MockServer, version: &str) -> Release {
    Release {
        version: version.into(),
        build: Some("123".into()),
        url: format!("{}/Antigravity.dmg", server.uri()),
        sha512: None,
    }
}

#[tokio::test]
async fn cache_restore_and_renewal_preserve_verification_without_downloading_again() {
    let server = super::archive::serve(super::artifact::desktop_zip("2.35.1"), "").await;
    let cache = cache();
    let service = VerificationCache::new(provider(), cache.clone(), std::env::temp_dir());
    let client = reqwest::Client::new();
    let target = Selection::default().target();
    let release = fixture_release(&server, "2.35.1");
    let first = service
        .verify(&client, target, &release, None)
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap().len();
    let same = service
        .verify(&client, target, &release, Some(&first))
        .await
        .unwrap();
    assert_eq!(same.verified_at, first.verified_at);
    assert_eq!(cache.writes.load(Ordering::SeqCst), 1);
    let restarted = VerificationCache::new(provider(), cache.clone(), std::env::temp_dir());
    let restored = restarted.load(target).await.unwrap().unwrap();
    assert_eq!(restored.verified_at, first.verified_at);
    assert_eq!(first.changelist, 1_234_567_890);
    assert_eq!(restored.changelist, first.changelist);
    assert_eq!(cache.writes.load(Ordering::SeqCst), 1);
    assert_eq!(server.received_requests().await.unwrap().len(), requests);

    let releases = ReleaseService::new(cache.clone(), std::env::temp_dir()).unwrap();
    releases.restore().await;
    let restored = dashboard(&Selection::default(), &releases);
    assert_eq!(restored.version, release.version);
    assert!(restored.user_agent.contains("cl=1234567890"));
    assert_eq!(restored.verified_at, Some(first.verified_at));
    assert_eq!(
        restored.release.unwrap().status,
        DesktopReleaseStatus::Unchecked
    );
    releases.observe(target, Some(release));
    releases.update().await.unwrap();
    assert_eq!(cache.writes.load(Ordering::SeqCst), 2);
    assert_eq!(server.received_requests().await.unwrap().len(), requests);
    assert_eq!(
        dashboard(&Selection::default(), &releases).verified_at,
        Some(first.verified_at)
    );
}

#[tokio::test]
async fn latest_profile_switches_version_and_changelist_only_after_verified_publication() {
    let old_server = super::archive::serve(super::artifact::desktop_zip("2.35.1"), "").await;
    let new_server = super::archive::serve(
        super::artifact::desktop_zip_with_changelist("2.36.0", 2_345_678_901),
        "",
    )
    .await;
    let cache = cache();
    let service = VerificationCache::new(provider(), cache.clone(), std::env::temp_dir());
    let target = Selection::default().target();
    let client = reqwest::Client::new();
    let old = service
        .verify(
            &client,
            target,
            &fixture_release(&old_server, "2.35.1"),
            None,
        )
        .await
        .unwrap();
    let new_release = fixture_release(&new_server, "2.36.0");
    let releases = ReleaseService::new(cache.clone(), std::env::temp_dir()).unwrap();
    releases.restore().await;
    let before = dashboard(&Selection::default(), &releases);
    let frozen = default_profile(&releases).frozen();
    releases.observe(target, Some(new_release.clone()));
    let pending = dashboard(&Selection::default(), &releases);
    assert_eq!(pending.user_agent, before.user_agent);
    let observation = pending.release.unwrap();
    assert_eq!(observation.status, DesktopReleaseStatus::UpdateAvailable);
    assert_eq!(observation.latest_version.as_deref(), Some("2.36.0"));

    cache.fail.store(true, Ordering::SeqCst);
    assert!(releases.update().await.is_err());
    let failed = dashboard(&Selection::default(), &releases);
    assert_eq!(failed.user_agent, before.user_agent);
    assert_eq!(failed.verified_at, Some(old.verified_at));
    assert_eq!(failed.release.unwrap().status, DesktopReleaseStatus::Failed);

    cache.fail.store(false, Ordering::SeqCst);
    let new = service
        .verify(&client, target, &new_release, Some(&old))
        .await
        .unwrap();
    releases.update().await.unwrap();
    let after = dashboard(&Selection::default(), &releases);
    assert_eq!(after.version, new_release.version);
    assert!(after.user_agent.contains("cl=2345678901"));
    assert_eq!(after.verified_at, Some(new.verified_at));
    assert_eq!(after.release.unwrap().status, DesktopReleaseStatus::Current);
    assert_eq!(
        ClientProfile::from_frozen(&frozen).unwrap().user_agent(),
        before.user_agent
    );
}

#[tokio::test]
async fn conflicting_artifact_for_same_build_or_failed_cache_do_not_publish_verification() {
    let server = super::archive::serve(super::artifact::desktop_zip("2.35.1"), "").await;
    let cache = cache();
    let service = VerificationCache::new(provider(), cache.clone(), std::env::temp_dir());
    let client = reqwest::Client::new();
    let target = Selection::default().target();
    let release = fixture_release(&server, "2.35.1");
    service
        .verify(&client, target, &release, None)
        .await
        .unwrap();
    let original = cache
        .profiles
        .lock()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone();
    let changed = Release {
        url: format!("{}/unexpected.dmg", server.uri()),
        ..release.clone()
    };
    assert!(
        service
            .verify(&client, target, &changed, None)
            .await
            .is_err()
    );
    cache.fail.store(true, Ordering::SeqCst);
    assert!(
        service
            .verify(&client, target, &release, None)
            .await
            .is_err()
    );
    cache.fail.store(false, Ordering::SeqCst);
    let corrupted = ProviderArtifactProfile::new(
        ProviderKind::new("openai").unwrap(),
        original.artifact_key().into(),
        original.artifact_sequence(),
        original.verified_at(),
        original.profile().clone(),
    );
    cache
        .profiles
        .lock()
        .unwrap()
        .insert(original.artifact_key().into(), corrupted);
    assert!(
        service
            .verify(&client, target, &release, None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn same_version_rebuild_is_verified_before_publication_and_restored_after_restart() {
    let version = "2.35.1";
    let first_server = super::archive::serve(super::artifact::desktop_zip(version), "").await;
    let good = super::archive::serve(
        super::artifact::desktop_zip_with_changelist(version, 2_345_678_901),
        "",
    )
    .await;
    let bad = super::archive::serve(super::artifact::desktop_zip("2.35.0"), "").await;
    let cache = cache();
    let client = reqwest::Client::new();
    let service = VerificationCache::new(provider(), cache.clone(), std::env::temp_dir());
    let target = Selection::default().target();
    let first_release = fixture_release(&first_server, version);
    let first = service
        .verify(&client, target, &first_release, None)
        .await
        .unwrap();
    let releases = ReleaseService::new(cache.clone(), std::env::temp_dir()).unwrap();
    releases.restore().await;
    let frozen = default_profile(&releases).frozen();

    let candidate = |server: &wiremock::MockServer| Release {
        build: Some("124".into()),
        ..fixture_release(server, version)
    };
    assert!(
        service
            .verify(&client, target, &candidate(&bad), Some(&first))
            .await
            .is_err()
    );
    assert!(!bad.received_requests().await.unwrap().is_empty());
    assert_eq!(
        service.load(target).await.unwrap().unwrap().release,
        first_release
    );
    assert_eq!(cache.writes.load(Ordering::SeqCst), 1);

    let release = candidate(&good);
    releases.observe(target, Some(release.clone()));
    let pending = dashboard(&Selection::default(), &releases);
    assert_eq!(
        pending.release.unwrap().status,
        DesktopReleaseStatus::UpdateAvailable
    );
    assert!(pending.user_agent.contains("cl=1234567890"));
    let new = service
        .verify(&client, target, &release, Some(&first))
        .await
        .unwrap();
    assert!(!good.received_requests().await.unwrap().is_empty());
    assert_eq!(new.changelist, 2_345_678_901);
    releases.update().await.unwrap();
    let updated = dashboard(&Selection::default(), &releases);
    assert_eq!(
        updated.release.unwrap().status,
        DesktopReleaseStatus::Current
    );
    assert_eq!(updated.version, version);
    assert!(updated.user_agent.contains("cl=2345678901"));
    assert_eq!(
        ClientProfile::from_frozen(&frozen).unwrap().user_agent(),
        pending.user_agent
    );
    let restarted = ReleaseService::new(cache, std::env::temp_dir()).unwrap();
    restarted.restore().await;
    assert_eq!(default_profile(&restarted).user_agent(), updated.user_agent);
}

#[tokio::test]
async fn concurrent_rebuilds_cannot_overwrite_each_other_or_block_the_next_patch() {
    let version = "2.35.1";
    let server = super::archive::serve(super::artifact::desktop_zip(version), "").await;
    let cache = cache();
    let service = VerificationCache::new(provider(), cache.clone(), std::env::temp_dir());
    let client = reqwest::Client::new();
    let target = Selection::default().target();
    let first = fixture_release(&server, version);
    service.verify(&client, target, &first, None).await.unwrap();
    let previous = service.load(target).await.unwrap().unwrap();
    let candidate = |id: &str| Release {
        build: Some(id.into()),
        ..first.clone()
    };
    let a = candidate("124");
    let b = candidate("125");
    let (a, b) = tokio::join!(
        service.verify(&client, target, &a, Some(&previous)),
        service.verify(&client, target, &b, Some(&previous)),
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let winner = a.or(b).unwrap();
    let published = service.load(target).await.unwrap().unwrap();
    assert_eq!(published.release, winner.release);
    assert_eq!(published.changelist, previous.changelist);
    assert!(
        service
            .verify(&client, target, &first, Some(&previous))
            .await
            .is_err()
    );

    let patch = "2.35.2";
    let patch_server = super::archive::serve(super::artifact::desktop_zip(patch), "").await;
    let patched = service
        .verify(
            &client,
            target,
            &fixture_release(&patch_server, patch),
            Some(&published),
        )
        .await
        .unwrap();
    assert_eq!(patched.release.version, patch);
    assert!(
        service
            .verify(&client, target, &first, Some(&patched))
            .await
            .is_err()
    );
    assert_eq!(cache.writes.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn version_disagreement_leaves_the_previous_cache_intact() {
    let server = super::archive::serve(super::artifact::desktop_zip("2.35.1"), "").await;
    let cache = cache();
    let service = VerificationCache::new(provider(), cache.clone(), std::env::temp_dir());
    let client = reqwest::Client::new();
    let target = Selection::default().target();
    let release = fixture_release(&server, "2.35.1");
    let first = service
        .verify(&client, target, &release, None)
        .await
        .unwrap();
    let newer = Release {
        version: "2.36.0".into(),
        ..release
    };
    assert!(
        service
            .verify(&client, target, &newer, Some(&first))
            .await
            .is_err()
    );
    assert_eq!(cache.writes.load(Ordering::SeqCst), 1);
    let old = cache
        .profiles
        .lock()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone();
    assert_eq!(
        chrono::DateTime::<chrono::Utc>::from(old.verified_at()),
        first.verified_at
    );
}
