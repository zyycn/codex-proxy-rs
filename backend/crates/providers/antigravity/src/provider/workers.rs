//! 一次性装配凭据续期、目录修复与本地发布资料检查任务

use crate::credential::catalog::{CatalogService, CatalogTask};
use crate::{
    credential::CredentialService,
    profile::{ReleaseService, ReleaseTask},
};
use futures::{StreamExt, future::BoxFuture, stream};
use gateway_admin::ports::provider::ProviderAdminErrorKind as Kind;
use gateway_core::task::{ScheduledTask, WorkerCycleContext, WorkerTaskError};
use gateway_core::task::{
    WorkerContribution, WorkerDefinitionError, WorkerId, WorkerKind, WorkerLeaseRequest,
    WorkerRegistration, WorkerRunnable, WorkerSchedule,
};
use std::{sync::Arc, time::Duration};

pub(crate) fn contributions(
    credentials: Arc<CredentialService>,
    catalog: Arc<CatalogService>,
    release: Arc<ReleaseService>,
    quota: Arc<crate::credential::quota::QuotaService>,
) -> Result<Vec<WorkerContribution>, WorkerDefinitionError> {
    let refresh_id = WorkerId::try_new(WorkerKind::OAuthRefresh, "antigravity")?;
    let ttl = Duration::from_secs(900);
    let refresh = WorkerRegistration::try_new(
        refresh_id.clone(),
        WorkerRunnable::Scheduled {
            schedule: WorkerSchedule::try_new(
                Duration::from_secs(30),
                Duration::from_secs(1),
                Duration::from_secs(60),
                ttl,
                Duration::from_secs(300),
            )?,
            lease: Some(WorkerLeaseRequest::try_new(refresh_id, ttl)?),
            task: Box::new(RefreshTask { credentials }),
        },
    )?;
    // 发布资料由各实例本地冻结，不共享账号级租约
    let release = WorkerRegistration::try_new(
        WorkerId::try_new(WorkerKind::ProviderRuntime, "antigravity-client-releases")?,
        WorkerRunnable::Scheduled {
            schedule: WorkerSchedule::try_new(
                Duration::from_secs(60),
                Duration::from_secs(5),
                Duration::from_secs(300),
                ttl,
                Duration::from_secs(300),
            )?,
            lease: None,
            task: Box::new(ReleaseTask(release)),
        },
    )?;
    let sync = WorkerContribution::shared_cache_sync(
        "antigravity",
        Box::new(SharedCatalogSync(catalog.clone())),
    )?;
    let catalog_id =
        WorkerId::try_new(WorkerKind::QuotaCatalogHealth, "antigravity-model-catalog")?;
    let catalog = WorkerRegistration::try_new(
        catalog_id.clone(),
        WorkerRunnable::Scheduled {
            schedule: WorkerSchedule::try_new(
                Duration::from_secs(30),
                Duration::from_secs(2),
                Duration::from_secs(60),
                ttl,
                Duration::from_secs(300),
            )?,
            lease: Some(WorkerLeaseRequest::try_new(catalog_id, ttl)?),
            task: Box::new(CatalogTask(catalog)),
        },
    )?;
    let quota_id = WorkerId::try_new(WorkerKind::QuotaCatalogHealth, "antigravity-quota")?;
    let quota = WorkerRegistration::try_new(
        quota_id.clone(),
        WorkerRunnable::Scheduled {
            // 单账号上游失败独立退避，共享依赖故障仍交宿主监督
            schedule: WorkerSchedule::try_new(
                Duration::from_secs(30),
                crate::credential::quota::QUERY_RETRY_INITIAL,
                crate::credential::quota::QUERY_RETRY_MAX,
                ttl,
                Duration::from_secs(300),
            )?,
            lease: Some(WorkerLeaseRequest::try_new(quota_id, ttl)?),
            task: Box::new(crate::credential::quota::QuotaTask(quota)),
        },
    )?;
    Ok(vec![
        WorkerContribution::Registration(quota),
        WorkerContribution::Registration(refresh),
        WorkerContribution::Registration(catalog),
        WorkerContribution::Registration(release),
        sync,
    ])
}

pub(crate) fn warmup(
    provider: Arc<super::AntigravityProvider>,
    timezone: gateway_core::time::DeploymentTimeZone,
) -> Result<WorkerContribution, WorkerDefinitionError> {
    let id = WorkerId::try_new(WorkerKind::QuotaCatalogHealth, "antigravity-account-warmup")?;
    let ttl = Duration::from_secs(900);
    Ok(WorkerContribution::Registration(
        WorkerRegistration::try_new(
            id.clone(),
            WorkerRunnable::Scheduled {
                schedule: WorkerSchedule::try_new(
                    Duration::from_secs(30),
                    Duration::from_secs(2),
                    Duration::from_secs(60),
                    ttl,
                    Duration::from_secs(300),
                )?,
                lease: Some(WorkerLeaseRequest::try_new(id, ttl)?),
                task: Box::new(super::warmup::WarmupTask { provider, timezone }),
            },
        )?,
    ))
}

struct SharedCatalogSync(Arc<CatalogService>);

impl ScheduledTask for SharedCatalogSync {
    fn run_cycle(&self, context: WorkerCycleContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            context
                .cancellation()
                .run_until_cancelled(self.0.catalogs())
                .await
                .transpose()
                .map(|_| ())
                .map_err(|error| {
                    WorkerTaskError::safe("读取 Antigravity 共享目录失败").with_source(error)
                })
        })
    }
}

struct RefreshTask {
    credentials: Arc<CredentialService>,
}

impl ScheduledTask for RefreshTask {
    fn run_cycle(&self, context: WorkerCycleContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            let cancellation = context.cancellation();
            let Some(batch) = cancellation
                .run_until_cancelled(self.credentials.refresh_candidates())
                .await
            else {
                return Ok(());
            };
            let (candidates, concurrency) = batch?;
            if candidates.is_empty() {
                return Ok(());
            }
            let mut updates = stream::iter(candidates)
                .map(|loaded| async move {
                    if cancellation.is_cancelled() {
                        return Ok(());
                    }
                    self.credentials.refresh_due(&loaded).await.map(|_| ())
                })
                .buffer_unordered(concurrency);
            // 取消时停止发起新请求，已交换的 refresh token 仍要等 CAS 完成
            let mut first_error = None;
            while let Some(result) = updates.next().await {
                if let Err(e) = result
                    && !matches!(e.kind(), Kind::Conflict | Kind::CredentialRefreshRequired)
                {
                    first_error.get_or_insert(e);
                }
            }
            if let Some(error) = first_error {
                Err(WorkerTaskError::safe("部分 Antigravity 账号续期失败").with_source(error))
            } else {
                Ok(())
            }
        })
    }
}
