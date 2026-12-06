//! 复用共享制品缓存，核验事实必须绑定完整发布资料和目标平台

use super::{
    artifact::{self, Release},
    selection::{ReleaseTarget, valid_version},
};
use chrono::{DateTime, Utc};
use gateway_core::{
    account::OpaqueProviderData,
    provider_ports::{ProviderArtifactProfile, ProviderArtifactProfileCachePort},
    routing::ProviderKind,
    task::WorkerTaskError,
};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

const CACHE_TTL: Duration = Duration::from_secs(30 * 86400);
const RENEW_INTERVAL: Duration = Duration::from_secs(86400);

#[derive(Clone)]
pub(crate) struct VerifiedArtifact {
    pub(crate) release: Release,
    pub(crate) changelist: u64,
    pub(crate) verified_at: DateTime<Utc>,
    cache_sequence: u64,
    renewed_at: Option<Instant>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    target: ReleaseTarget,
    release: Release,
    changelist: u64,
}

pub(crate) struct VerificationCache {
    provider: ProviderKind,
    cache: Arc<dyn ProviderArtifactProfileCachePort>,
    artifact_dir: PathBuf,
}
impl VerificationCache {
    pub(crate) fn new(
        provider: ProviderKind,
        cache: Arc<dyn ProviderArtifactProfileCachePort>,
        artifact_dir: PathBuf,
    ) -> Self {
        Self {
            provider,
            cache,
            artifact_dir,
        }
    }

    pub(crate) async fn load(
        &self,
        target: ReleaseTarget,
    ) -> Result<Option<VerifiedArtifact>, WorkerTaskError> {
        let key = key(target);
        let Some(cached) = self
            .cache
            .read(&self.provider, &key)
            .await
            .map_err(|e| error().with_source(e))?
        else {
            return Ok(None);
        };
        let payload: Payload = serde_json::from_value(serde_json::Value::Object(
            cached.profile().expose_to_provider().clone(),
        ))
        .map_err(|e| error().with_source(e))?;
        if cached.provider_kind() != &self.provider
            || cached.artifact_key() != key
            || payload.target != target
            || payload.changelist == 0
            || !valid_version(&payload.release.version)
            || cached.artifact_sequence() < sequence(&payload.release.version)?
        {
            return Err(error());
        }
        Ok(Some(VerifiedArtifact {
            release: payload.release,
            changelist: payload.changelist,
            verified_at: cached.verified_at().into(),
            cache_sequence: cached.artifact_sequence(),
            renewed_at: None,
        }))
    }

    pub(crate) async fn verify(
        &self,
        client: &reqwest::Client,
        target: ReleaseTarget,
        release: &Release,
        previous: Option<&VerifiedArtifact>,
    ) -> Result<VerifiedArtifact, WorkerTaskError> {
        if let Some(previous) = previous
            && previous.release == *release
            && previous
                .renewed_at
                .is_some_and(|at| at.elapsed() < RENEW_INTERVAL)
        {
            return Ok(previous.clone());
        }
        let cached = self.load(target).await?;
        let current = previous
            .into_iter()
            .chain(cached.as_ref())
            .max_by_key(|artifact| artifact.cache_sequence);
        let version_sequence = sequence(&release.version)?;
        let (cache_sequence, verified_at, changelist) = match current {
            Some(current) if current.release == *release => (
                current.cache_sequence,
                current.verified_at,
                current.changelist,
            ),
            _ => {
                let mut cache_sequence = version_sequence;
                if let Some(current) = current {
                    let current_version = sequence(&current.release.version)?;
                    if version_sequence < current_version
                        || (version_sequence == current_version
                            && release.build == current.release.build)
                        || previous.is_some_and(|p| {
                            p.release == *release && p.cache_sequence < current.cache_sequence
                        })
                    {
                        return Err(WorkerTaskError::safe(
                            "Antigravity 发布资料回退或与已核验构建冲突",
                        ));
                    }
                    // 旧缓存以版本编码为序号；同版本重发和紧随其后的补丁版本也需单调递增
                    cache_sequence = version_sequence
                        .max(current.cache_sequence.checked_add(1).ok_or_else(error)?);
                }
                let changelist = artifact::verify(
                    client,
                    target,
                    &release.version,
                    &release.url,
                    release.sha512.as_deref(),
                    &self.artifact_dir,
                )
                .await?;
                (cache_sequence, Utc::now(), changelist)
            }
        };
        let payload = serde_json::to_value(Payload {
            target,
            release: release.clone(),
            changelist,
        })
        .map_err(|e| error().with_source(e))?;
        let serde_json::Value::Object(payload) = payload else {
            return Err(error());
        };
        let profile = ProviderArtifactProfile::new(
            self.provider.clone(),
            key(target),
            cache_sequence,
            verified_at.into(),
            OpaqueProviderData::new(payload),
        );
        if !self
            .cache
            .replace_if_newer(profile, CACHE_TTL)
            .await
            .map_err(|e| error().with_source(e))?
        {
            return Err(error());
        }
        Ok(VerifiedArtifact {
            release: release.clone(),
            changelist,
            verified_at,
            cache_sequence,
            renewed_at: Some(Instant::now()),
        })
    }
}

pub(crate) fn key(target: ReleaseTarget) -> String {
    let client = match target.client {
        super::selection::ClientKind::Desktop => "desktop",
        super::selection::ClientKind::Cli => "cli",
    };
    format!(
        "build-v1-{client}-{}-{}",
        target.platform.os_type(),
        target.arch.label()
    )
}

pub(crate) fn sequence(version: &str) -> Result<u64, WorkerTaskError> {
    let parts: Vec<u16> = version
        .split('.')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(|_| error())?;
    if parts.len() != 3 {
        return Err(error());
    }
    Ok(u64::from(parts[0]) << 32 | u64::from(parts[1]) << 16 | u64::from(parts[2]))
}
fn error() -> WorkerTaskError {
    WorkerTaskError::safe("Antigravity 已核验发布包缓存无效或不可用")
}
