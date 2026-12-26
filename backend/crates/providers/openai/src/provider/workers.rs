//! OpenAI Provider 向 Host 贡献的后台 worker

use super::*;
use crate::profile::cli_release::CliReleaseService;
use crate::profile::platform_release::PlatformDesktopReleaseService;
use gateway_core::task::WorkerDaemonContext;

pub(crate) struct ClientReleaseServices {
    pub desktop: Arc<CodexDesktopReleaseService>,
    pub cli: Arc<CliReleaseService>,
    pub platforms: Arc<PlatformDesktopReleaseService>,
}

pub(super) const WORKER_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
pub(super) const WORKER_MAXIMUM_BACKOFF: Duration = Duration::from_secs(60);
pub(super) const WORKER_LEASE_TTL: Duration = Duration::from_secs(15 * 60);
pub(super) const WORKER_LEASE_RENEWAL: Duration = Duration::from_secs(5 * 60);
pub(super) const OAUTH_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
pub(super) const QUOTA_CHECK_INTERVAL: Duration = Duration::from_secs(30);
pub(super) const DESKTOP_RELEASE_WORKER_OWNER: &str = "openai-desktop-release";
pub(super) const MODEL_ETAG_WORKER_OWNER: &str = "openai-model-etag";
pub(super) const MODEL_CATALOG_WORKER_OWNER: &str = "openai-model-catalog";
pub(super) const WARMUP_WORKER_OWNER: &str = "openai-account-warmup";
pub(super) const WARMUP_CHECK_INTERVAL: Duration = Duration::from_secs(30);

pub(crate) fn contributions(
    timezone: gateway_core::time::DeploymentTimeZone,
    refresh: Arc<CodexCredentialRefreshService>,
    quota: Arc<CodexCredentialQuotaService>,
    catalog: Arc<CodexCredentialCatalogService>,
    quota_refresh_policy: CodexQuotaRefreshPolicy,
    oauth_refresh_enabled: bool,
    releases: ClientReleaseServices,
) -> Result<Vec<WorkerContribution>, WorkerDefinitionError> {
    let refresh_id = WorkerId::try_new(WorkerKind::OAuthRefresh, PROVIDER_NAME)?;
    let quota_id = WorkerId::try_new(WorkerKind::QuotaCatalogHealth, PROVIDER_NAME)?;
    let catalog_id = WorkerId::try_new(WorkerKind::QuotaCatalogHealth, MODEL_CATALOG_WORKER_OWNER)?;
    let etag_id = WorkerId::try_new(WorkerKind::ProviderRuntime, MODEL_ETAG_WORKER_OWNER)?;
    let desktop_release_id =
        WorkerId::try_new(WorkerKind::ProviderRuntime, DESKTOP_RELEASE_WORKER_OWNER)?;
    let cli_release_id = WorkerId::try_new(WorkerKind::ProviderRuntime, "openai-cli-release")?;
    let warmup_id = WorkerId::try_new(WorkerKind::QuotaCatalogHealth, WARMUP_WORKER_OWNER)?;
    let catalog_interval = quota_refresh_policy.interval();
    let mut contributions = Vec::new();
    if oauth_refresh_enabled {
        contributions.push(WorkerContribution::Registration(scheduled_registration(
            refresh_id,
            OAUTH_REFRESH_INTERVAL,
            Box::new(OpenAiOAuthRefreshTask {
                service: refresh,
                catalog: Arc::clone(&catalog),
            }),
        )?));
    }
    contributions.extend([
        WorkerContribution::shared_cache_sync(
            PROVIDER_NAME,
            Box::new(SharedCatalogSync(Arc::clone(&catalog))),
        )?,
        WorkerContribution::Registration(scheduled_registration(
            WorkerId::try_new(
                WorkerKind::ProviderRuntime,
                "openai-platform-desktop-release",
            )?,
            APPCAST_POLL_INTERVAL,
            Box::new(OpenAiPlatformDesktopReleaseTask {
                service: releases.platforms,
            }),
        )?),
        WorkerContribution::Registration(scheduled_registration(
            cli_release_id,
            APPCAST_POLL_INTERVAL,
            Box::new(OpenAiCliReleaseTask {
                service: releases.cli,
            }),
        )?),
        WorkerContribution::Registration(scheduled_registration(
            quota_id,
            QUOTA_CHECK_INTERVAL,
            Box::new(OpenAiQuotaTask {
                quota: Arc::clone(&quota),
            }),
        )?),
        WorkerContribution::Registration(scheduled_registration(
            warmup_id,
            WARMUP_CHECK_INTERVAL,
            Box::new(OpenAiWarmupTask::new(Arc::clone(&quota), timezone)),
        )?),
        WorkerContribution::Registration(scheduled_registration(
            catalog_id,
            catalog_interval,
            Box::new(OpenAiCatalogTask {
                catalog: Arc::clone(&catalog),
                interval: catalog_interval,
            }),
        )?),
        WorkerContribution::Registration(WorkerRegistration::try_new(
            etag_id,
            WorkerRunnable::Daemon {
                restart: DaemonRestartPolicy::try_new(
                    WORKER_INITIAL_BACKOFF,
                    WORKER_MAXIMUM_BACKOFF,
                )?,
                task: Box::new(OpenAiCatalogEtagTask { catalog }),
            },
        )?),
        WorkerContribution::Registration(scheduled_registration(
            desktop_release_id,
            APPCAST_POLL_INTERVAL,
            Box::new(OpenAiDesktopReleaseTask {
                service: releases.desktop,
            }),
        )?),
    ]);
    Ok(contributions)
}

pub(super) fn scheduled_registration(
    id: WorkerId,
    interval: Duration,
    task: Box<dyn ScheduledTask>,
) -> Result<WorkerRegistration, WorkerDefinitionError> {
    let schedule = WorkerSchedule::try_new(
        interval,
        WORKER_INITIAL_BACKOFF,
        WORKER_MAXIMUM_BACKOFF,
        WORKER_LEASE_TTL,
        WORKER_LEASE_RENEWAL,
    )?;
    // 版本资料保存在进程内，不能由其他副本替本机更新
    let lease = (id.kind() != WorkerKind::ProviderRuntime)
        .then(|| WorkerLeaseRequest::try_new(id.clone(), WORKER_LEASE_TTL))
        .transpose()?;
    WorkerRegistration::try_new(
        id,
        WorkerRunnable::Scheduled {
            schedule,
            lease,
            task,
        },
    )
}

pub(super) struct OpenAiOAuthRefreshTask {
    catalog: Arc<CodexCredentialCatalogService>,
    service: Arc<CodexCredentialRefreshService>,
}

impl ScheduledTask for OpenAiOAuthRefreshTask {
    fn run_cycle(&self, context: WorkerCycleContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            let outcomes = self
                .service
                .refresh_due_until(context.cancellation())
                .await
                .map_err(|error| WorkerTaskError::safe("令牌刷新失败").with_source(error))?;
            let mut changed = Vec::new();
            let mut refreshed = 0_u64;
            let mut invalidated = 0_u64;
            let mut banned = 0_u64;
            let mut transient = 0_u64;
            let mut lease_unavailable = 0_u64;
            let mut stale = 0_u64;
            let mut failed = 0_u64;
            let mut transient_accounts = Vec::new();
            let mut failed_accounts = Vec::new();
            for outcome in &outcomes {
                match outcome {
                    CodexCredentialRefreshOutcome::Refreshed { account_id, .. } => {
                        refreshed += 1;
                        changed.push(account_id);
                    }
                    CodexCredentialRefreshOutcome::Invalidated { account_id } => {
                        invalidated += 1;
                        changed.push(account_id);
                    }
                    CodexCredentialRefreshOutcome::Banned { account_id } => {
                        banned += 1;
                        changed.push(account_id);
                    }
                    CodexCredentialRefreshOutcome::Transient { account_id } => {
                        transient += 1;
                        transient_accounts.push(account_id);
                    }
                    CodexCredentialRefreshOutcome::LeaseUnavailable { .. } => {
                        lease_unavailable += 1;
                    }
                    CodexCredentialRefreshOutcome::Stale { .. } => stale += 1,
                    CodexCredentialRefreshOutcome::Failed { account_id } => {
                        failed += 1;
                        failed_accounts.push(account_id);
                    }
                }
            }
            if !changed.is_empty() {
                let ids = changed
                    .into_iter()
                    .map(|id| gateway_core::account::ProviderAccountId::new(id.as_str()))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| WorkerTaskError::safe("账号 ID 无效").with_source(error))?;
                self.catalog
                    .invalidate_accounts(&ids)
                    .await
                    .map_err(|error| {
                        WorkerTaskError::safe("凭据已更新，模型目录缓存清理失败").with_source(error)
                    })?;
            }
            if !outcomes.is_empty() {
                tracing::info!(
                    refreshed,
                    invalidated,
                    banned,
                    transient,
                    lease_unavailable,
                    stale,
                    failed,
                    "OpenAI OAuth refresh cycle completed"
                );
            }
            if transient > 0 || failed > 0 {
                tracing::warn!(
                    refreshed,
                    invalidated,
                    banned,
                    transient,
                    lease_unavailable,
                    stale,
                    failed,
                    transient_accounts = ?transient_accounts,
                    failed_accounts = ?failed_accounts,
                    "OpenAI OAuth refresh cycle contained operational failures"
                );
            }
            Ok(())
        })
    }
}

pub(super) struct OpenAiQuotaTask {
    quota: Arc<CodexCredentialQuotaService>,
}

pub(super) struct OpenAiCatalogTask {
    catalog: Arc<CodexCredentialCatalogService>,
    /// 配置的目录刷新周期；用于成功周期尾部的随机抖动。
    interval: Duration,
}

pub(super) struct OpenAiCatalogEtagTask {
    catalog: Arc<CodexCredentialCatalogService>,
}

pub(super) struct OpenAiDesktopReleaseTask {
    service: Arc<CodexDesktopReleaseService>,
}

impl ScheduledTask for OpenAiDesktopReleaseTask {
    fn run_cycle(&self, context: WorkerCycleContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            let refresh = self.service.refresh();
            tokio::pin!(refresh);
            let result = tokio::select! {
                () = context.cancellation().cancelled() => return Ok(()),
                result = &mut refresh => result,
            };
            if let Err(error) = result {
                // 上游检查失败已经作为 Provider 观察事实保存；本周期本身正常完成，
                // 避免 Host 的短退避持续请求固定官方 appcast
                tracing::warn!(error = %error, "OpenAI Desktop release check failed");
            }
            Ok(())
        })
    }
}

impl ScheduledTask for OpenAiQuotaTask {
    fn run_cycle(&self, context: WorkerCycleContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            match self
                .quota
                .synchronize_until(std::time::SystemTime::now(), context.cancellation())
                .await
            {
                Ok(summary) if summary.has_operational_failures() => {
                    tracing::warn!(
                        updated = summary.updated,
                        exhausted = summary.exhausted,
                        banned = summary.banned,
                        revoked = summary.revoked,
                        transient = summary.transient,
                        stale = summary.stale,
                        "OpenAI quota cycle contained operational failures"
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    return Err(WorkerTaskError::safe("额度同步失败").with_source(error));
                }
            }
            Ok(())
        })
    }
}

struct SharedCatalogSync(Arc<CodexCredentialCatalogService>);

impl ScheduledTask for SharedCatalogSync {
    fn run_cycle(&self, context: WorkerCycleContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            context
                .cancellation()
                .run_until_cancelled(async {
                    // 初始化已经成功读取一次目录，首轮只等剩余间隔，失败或过期则立即读取
                    if let Some(restored) = self.0.restored_at()? {
                        let next = restored + WorkerContribution::SHARED_CACHE_SYNC_INTERVAL;
                        if next > tokio::time::Instant::now() {
                            tokio::time::sleep_until(next).await;
                        }
                    }
                    self.0.restore().await
                })
                .await
                .unwrap_or(Ok(()))
                .map_err(|error| {
                    WorkerTaskError::safe("读取 OpenAI 共享目录失败").with_source(error)
                })
        })
    }
}

impl ScheduledTask for OpenAiCatalogTask {
    fn run_cycle(&self, context: WorkerCycleContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            let Some(result) = context
                .cancellation()
                .run_until_cancelled(self.catalog.refresh_catalogs())
                .await
            else {
                return Ok(());
            };
            result.map_err(|error| WorkerTaskError::safe("模型目录同步失败").with_source(error))?;
            // 成功周期尾部追加抖动，首轮刷新和失败重试不额外等待
            let jitter =
                crate::jitter::catalog_refresh_jitter(crate::jitter::random_u64(), self.interval);
            context
                .cancellation()
                .run_until_cancelled(tokio::time::sleep(jitter))
                .await;
            Ok(())
        })
    }
}

impl DaemonTask for OpenAiCatalogEtagTask {
    fn run(&self, context: WorkerDaemonContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            let cancellation = context.cancellation();
            loop {
                tokio::select! {
                    () = cancellation.cancelled() => return Ok(()),
                    () = self.catalog.wait_for_refresh() => {},
                };
                let result = tokio::select! {
                    ()=cancellation.cancelled()=>return Ok(()),
                    result=self.catalog.refresh_catalogs()=>result,
                };
                if let Err(error) = result {
                    self.catalog.schedule_refresh();
                    return Err(WorkerTaskError::safe("模型目录刷新失败").with_source(error));
                }
                context.succeeded();
            }
        })
    }
}

struct OpenAiCliReleaseTask {
    service: Arc<CliReleaseService>,
}

impl ScheduledTask for OpenAiCliReleaseTask {
    fn run_cycle(&self, context: WorkerCycleContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            tokio::select! {
                () = context.cancellation().cancelled() => {},
                result = self.service.refresh() => {
                    if let Err(error) = result { tracing::warn!(error = %error, "OpenAI CLI release check failed"); }
                }
            }
            Ok(())
        })
    }
}

struct OpenAiPlatformDesktopReleaseTask {
    service: Arc<PlatformDesktopReleaseService>,
}
impl ScheduledTask for OpenAiPlatformDesktopReleaseTask {
    fn run_cycle(&self, context: WorkerCycleContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            tokio::select! {
                () = context.cancellation().cancelled() => {},
                () = self.service.refresh() => {},
            }
            Ok(())
        })
    }
}

pub(super) struct OpenAiWarmupTask {
    timezone: gateway_core::time::DeploymentTimeZone,
    quota: Arc<CodexCredentialQuotaService>,
}

impl OpenAiWarmupTask {
    pub(super) fn new(
        quota: Arc<CodexCredentialQuotaService>,
        timezone: gateway_core::time::DeploymentTimeZone,
    ) -> Self {
        Self { timezone, quota }
    }
}

impl ScheduledTask for OpenAiWarmupTask {
    fn run_cycle(&self, context: WorkerCycleContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            let cancellation = context.cancellation();
            let Some(cron_result) = cancellation
                .run_until_cancelled(self.run_cron_cycle())
                .await
            else {
                return Ok(());
            };
            let Some(bucket_result) = cancellation
                .run_until_cancelled(self.quota.execute_bucket_warmup_at(chrono::Utc::now()))
                .await
            else {
                return Ok(());
            };
            if let Err(error) = bucket_result {
                tracing::warn!(error = %error, "OpenAI quota bucket warmup cycle failed");
            }
            cron_result
        })
    }
}

impl OpenAiWarmupTask {
    async fn run_cron_cycle(&self) -> Result<(), WorkerTaskError> {
        let policy = self
            .quota
            .runtime_policy()
            .load_warmup_policy()
            .await
            .map_err(|error| WorkerTaskError::safe("预热策略加载失败").with_source(error))?;
        if !policy.enabled() {
            return Ok(());
        }
        use chrono::Timelike as _;
        let now = chrono::Utc::now();
        let local_now = self.timezone.local(now);
        // 回拨产生的第二个相同时刻不能再次执行
        if self
            .timezone
            .resolve_local(local_now.naive_local())
            .is_none_or(|first| first != now)
        {
            return Ok(());
        }
        let slot = local_now
            .naive_local()
            .with_second(0)
            .and_then(|value| value.with_nanosecond(0))
            .ok_or_else(|| WorkerTaskError::safe("预热时间无效"))?;
        if !policy.matches_slot(slot) {
            return Ok(());
        }
        let Some(model) = policy.model() else {
            return Err(WorkerTaskError::safe("未设置预热模型"));
        };
        if !self
            .quota
            .runtime_policy()
            .claim_warmup_slot(self.timezone, slot)
            .await
            .map_err(|source| WorkerTaskError::safe("无法领取本次预热任务").with_source(source))?
        {
            return Ok(());
        }
        tracing::info!(%slot, model, "OpenAI account warmup cycle started");
        match self.quota.execute_warmup(model).await {
            Ok(summary) => {
                tracing::info!(
                    warmed_up = summary.warmed_up,
                    skipped_active = summary.skipped_active,
                    skipped_exhausted = summary.skipped_exhausted,
                    failed = summary.failed,
                    "OpenAI account warmup cycle completed"
                );
            }
            Err(error) => {
                tracing::warn!(error = %error, "OpenAI account warmup cycle failed");
            }
        }
        Ok(())
    }
}
