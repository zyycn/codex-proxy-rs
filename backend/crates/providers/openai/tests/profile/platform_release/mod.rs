//! 验证各平台发行缓存的独立更新、失败保留与回退拒绝

use futures::future::BoxFuture;
use gateway_core::provider_ports::{
    ProviderArtifactProfile, ProviderArtifactProfileCachePort, ProviderStoreError,
};
use gateway_core::routing::ProviderKind;
use provider_openai::profile::CodexWireProfileState;
use provider_openai::profile::platform_release::{
    DesktopArtifactTransport, DesktopTarget, PlatformDesktopReleaseService, TARGETS,
    VerifiedArtifact,
};
use provider_openai::profile::selection::{ClientKind, ClientProfileSelection};
use serde_json::json;
use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod artifact;
mod range;
mod xz;

#[derive(Default)]
struct Cache {
    profiles: Mutex<BTreeMap<String, ProviderArtifactProfile>>,
    reject: AtomicBool,
    writes: AtomicUsize,
}
impl ProviderArtifactProfileCachePort for Cache {
    fn read<'a>(
        &'a self,
        _provider: &'a ProviderKind,
        key: &'a str,
    ) -> BoxFuture<'a, Result<Option<ProviderArtifactProfile>, ProviderStoreError>> {
        Box::pin(async move { Ok(self.profiles.lock().unwrap().get(key).cloned()) })
    }
    fn replace_if_newer(
        &self,
        profile: ProviderArtifactProfile,
        _ttl: Duration,
    ) -> BoxFuture<'_, Result<bool, ProviderStoreError>> {
        Box::pin(async move {
            self.writes.fetch_add(1, Ordering::Relaxed);
            if self.reject.load(Ordering::Relaxed) {
                return Ok(false);
            }
            self.profiles
                .lock()
                .unwrap()
                .insert(profile.artifact_key().to_owned(), profile);
            Ok(true)
        })
    }
}
#[derive(Default)]
struct Transport {
    round: Mutex<u32>,
    seen_previous: Mutex<usize>,
}
impl DesktopArtifactTransport for Transport {
    fn fetch(
        &self,
        target: DesktopTarget,
        previous: Option<VerifiedArtifact>,
    ) -> BoxFuture<'_, io::Result<VerifiedArtifact>> {
        Box::pin(async move {
            let previous = previous.expect("target has an offline artifact");
            *self.seen_previous.lock().unwrap() += 1;
            let round = *self.round.lock().unwrap();
            if round == 1 && target == TARGETS[0] {
                return Err(io::Error::other("fixture outage"));
            }
            if round == 3 {
                return Ok(previous);
            }
            let build = if round == 2 {
                1
            } else {
                previous
                    .release
                    .desktop_build
                    .unwrap()
                    .parse::<u64>()
                    .unwrap()
                    + 1
            };
            Ok(serde_json::from_value(json!({
                "identity":{"etag":format!("\"{build}\""),"size":1000},
                "release":{
                    "codexVersion":format!("0.200.{round}"),
                    "desktopVersion":format!("30.1.{round}"),
                    "desktopBuild":build.to_string(),
                    "chromiumMajor":170 + round,
                    "verifiedAt":null
                }
            }))
            .unwrap())
        })
    }
}
fn service(
    state: CodexWireProfileState,
    cache: Arc<Cache>,
    transport: Arc<Transport>,
) -> PlatformDesktopReleaseService {
    PlatformDesktopReleaseService::new(
        ProviderKind::new("openai").unwrap(),
        state,
        cache,
        transport,
    )
}
#[tokio::test]
async fn releases_are_independent_atomic_cached_and_preserved_on_failures_or_rollback() {
    let state = CodexWireProfileState::new(super::wire_profile());
    let cache = Arc::new(Cache::default());
    let transport = Arc::new(Transport::default());
    let service = service(state.clone(), cache.clone(), transport.clone());
    service.refresh().await;
    let selection = ClientProfileSelection {
        platform: TARGETS[0].platform,
        ..Default::default()
    };
    let frozen = selection.resolve(&state).unwrap();
    assert_eq!(frozen.chromium_major, Some(170));
    *transport.round.lock().unwrap() = 1;
    service.refresh().await;
    assert_eq!(selection.resolve(&state).unwrap(), frozen);
    assert!(
        state
            .client_release_status(ClientKind::Desktop, TARGETS[0].platform, TARGETS[0].arch)
            .1
            .is_some()
    );
    assert_eq!(*transport.seen_previous.lock().unwrap(), 8);
    for target in TARGETS.into_iter().skip(1) {
        let mut preset = ClientProfileSelection {
            platform: target.platform,
            arch: Some(target.arch.into()),
            ..Default::default()
        };
        let latest = preset.resolve(&state).unwrap();
        assert_eq!(latest.codex_version, "0.200.1");
        assert_eq!(latest.chromium_major, Some(171));
        preset.version_lag = Some(1);
        assert_eq!(preset.resolve(&state).unwrap().chromium_major, Some(170));
    }
    *transport.round.lock().unwrap() = 2;
    service.refresh().await;
    assert_eq!(selection.resolve(&state).unwrap(), frozen);
    let restored = CodexWireProfileState::new(super::wire_profile());
    self::service(restored.clone(), cache, transport)
        .restore()
        .await;
    assert_eq!(selection.resolve(&restored).unwrap(), frozen);
}
#[tokio::test(start_paused = true)]
async fn unchanged_artifacts_renew_daily_and_keep_verification_time() {
    let state = CodexWireProfileState::new(super::wire_profile());
    let cache = Arc::new(Cache::default());
    let transport = Arc::new(Transport::default());
    *transport.round.lock().unwrap() = 3;
    let service = service(state.clone(), cache.clone(), transport);
    let target = TARGETS[0];
    let original = state.client_release(ClientKind::Desktop, target.platform, target.arch);
    service.refresh().await;
    assert_eq!(cache.writes.load(Ordering::Relaxed), 4);
    tokio::time::advance(Duration::from_secs(60 * 60)).await;
    service.refresh().await;
    assert_eq!(cache.writes.load(Ordering::Relaxed), 4);
    for day in 1..=31 {
        tokio::time::advance(Duration::from_secs(24 * 60 * 60)).await;
        service.refresh().await;
        assert_eq!(cache.writes.load(Ordering::Relaxed), 4 * (day + 1));
        assert_eq!(
            state.client_release(ClientKind::Desktop, target.platform, target.arch),
            original
        );
    }
    cache.reject.store(true, Ordering::Relaxed);
    tokio::time::advance(Duration::from_secs(24 * 60 * 60)).await;
    service.refresh().await;
    assert!(
        state
            .client_release_status(ClientKind::Desktop, target.platform, target.arch)
            .1
            .is_some()
    );
    cache.reject.store(false, Ordering::Relaxed);
    tokio::time::advance(Duration::from_secs(60 * 60)).await;
    service.refresh().await;
    assert_eq!(cache.writes.load(Ordering::Relaxed), 4 * 34);
    assert!(
        state
            .client_release_status(ClientKind::Desktop, target.platform, target.arch)
            .1
            .is_none()
    );
    assert_eq!(
        state.client_release(ClientKind::Desktop, target.platform, target.arch),
        original
    );
}

#[tokio::test]
async fn cache_rejection_preserves_previous_release_and_retries_same_artifact() {
    let state = CodexWireProfileState::new(super::wire_profile());
    let before = state.client_release(ClientKind::Desktop, TARGETS[0].platform, TARGETS[0].arch);
    let cache = Arc::new(Cache {
        reject: AtomicBool::new(true),
        ..Default::default()
    });
    let transport = Arc::new(Transport::default());
    let service = service(state.clone(), cache.clone(), transport);
    service.refresh().await;
    assert_eq!(
        state.client_release(ClientKind::Desktop, TARGETS[0].platform, TARGETS[0].arch),
        before
    );
    cache.reject.store(false, Ordering::Relaxed);
    service.refresh().await;
    assert_eq!(cache.writes.load(Ordering::Relaxed), 8);
    for target in TARGETS {
        assert_eq!(
            state
                .client_release(ClientKind::Desktop, target.platform, target.arch)
                .unwrap()
                .codex_version,
            "0.200.0"
        );
        assert!(
            state
                .client_release_status(ClientKind::Desktop, target.platform, target.arch)
                .1
                .is_none()
        );
    }
}
