//! xAI Provider 向 Host 贡献的后台 worker

use super::*;
use crate::credential::GrokCatalogCache;

pub(super) const WORKER_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
pub(super) const WORKER_MAXIMUM_BACKOFF: Duration = Duration::from_secs(60);
pub(super) const WORKER_LEASE_TTL: Duration = Duration::from_secs(15 * 60);
pub(super) const WORKER_LEASE_RENEWAL: Duration = Duration::from_secs(5 * 60);
pub(super) const OAUTH_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
pub(super) const QUOTA_CATALOG_INTERVAL: Duration = Duration::from_secs(5 * 60);
// rolling 24h 描述的是上游用量窗口，不代表从本次观测起封禁 24 小时；
// 缺少可信 reset 时间时按短周期探测策略恢复检查
pub(super) const EXHAUSTED_QUOTA_FALLBACK_RECHECK_INTERVAL: Duration = Duration::from_secs(10 * 60);
pub(super) const EXHAUSTED_QUOTA_REFRESH_RETRY_INTERVAL: Duration = QUOTA_CATALOG_INTERVAL;
pub(super) const CLI_RELEASE_WORKER_OWNER: &str = "xai-cli-release";

pub(crate) fn contributions(
    refresh: Arc<GrokCredentialRefreshService>,
    quota: Arc<GrokCredentialQuotaService>,
    catalog: Arc<GrokCredentialCatalogService>,
    shared: Arc<GrokCatalogCache>,
    accounts: Arc<dyn ProviderAccountStore>,
    provider_kind: ProviderKind,
    cli_release: Arc<GrokCliReleaseService>,
) -> Result<Vec<WorkerContribution>, WorkerDefinitionError> {
    let refresh_id = WorkerId::try_new(WorkerKind::OAuthRefresh, XAI_PROVIDER_NAME)?;
    let catalog_id = WorkerId::try_new(WorkerKind::QuotaCatalogHealth, XAI_PROVIDER_NAME)?;
    let release_id = WorkerId::try_new(WorkerKind::ProviderRuntime, CLI_RELEASE_WORKER_OWNER)?;
    Ok(vec![
        WorkerContribution::shared_cache_sync(
            XAI_PROVIDER_NAME,
            Box::new(SharedCatalogSync {
                catalog: Arc::clone(&catalog),
                shared: Arc::clone(&shared),
            }),
        )?,
        WorkerContribution::Registration(scheduled_registration(
            refresh_id,
            OAUTH_REFRESH_INTERVAL,
            Box::new(XaiOAuthRefreshTask { service: refresh }),
        )?),
        WorkerContribution::Registration(scheduled_registration(
            catalog_id,
            QUOTA_CATALOG_INTERVAL,
            Box::new(XaiQuotaCatalogTask {
                accounts,
                quota,
                catalog,
                shared,
                provider_kind,
                last_periodic_refresh_at: Mutex::new(BTreeMap::new()),
            }),
        )?),
        WorkerContribution::Registration(scheduled_registration(
            release_id,
            GROK_CLI_RELEASE_POLL_INTERVAL,
            Box::new(XaiCliReleaseTask {
                service: cli_release,
            }),
        )?),
    ])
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

pub(super) struct XaiOAuthRefreshTask {
    service: Arc<GrokCredentialRefreshService>,
}

pub(super) struct XaiCliReleaseTask {
    service: Arc<GrokCliReleaseService>,
}

impl ScheduledTask for XaiCliReleaseTask {
    fn run_cycle(&self, context: WorkerCycleContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            let refresh = self.service.refresh();
            tokio::pin!(refresh);
            let result = tokio::select! {
                () = context.cancellation().cancelled() => return Ok(()),
                result = &mut refresh => result,
            };
            if let Err(error) = result {
                tracing::warn!(error = %error, "xAI CLI release check failed");
            }
            Ok(())
        })
    }
}

impl ScheduledTask for XaiOAuthRefreshTask {
    fn run_cycle(&self, context: WorkerCycleContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            let outcomes = self
                .service
                .refresh_due_until(context.cancellation())
                .await
                .map_err(|error| WorkerTaskError::safe("令牌刷新失败").with_source(error))?;
            let failures = outcomes
                .iter()
                .filter(|outcome| {
                    matches!(
                        outcome,
                        GrokCredentialRefreshOutcome::Ambiguous { .. }
                            | GrokCredentialRefreshOutcome::Transient { .. }
                            | GrokCredentialRefreshOutcome::Failed { .. }
                    )
                })
                .count();
            if !outcomes.is_empty() {
                tracing::info!(
                    accounts = outcomes.len(),
                    failures,
                    "xAI OAuth refresh cycle completed"
                );
            }
            if failures > 0 {
                tracing::warn!(failures, "xAI OAuth refresh cycle contained failures");
            }
            Ok(())
        })
    }
}

struct SharedCatalogSync {
    catalog: Arc<GrokCredentialCatalogService>,
    shared: Arc<GrokCatalogCache>,
}

impl ScheduledTask for SharedCatalogSync {
    fn run_cycle(&self, context: WorkerCycleContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            context
                .cancellation()
                .run_until_cancelled(self.catalog.observe_shared(&self.shared))
                .await
                .unwrap_or(Ok(()))
                .map_err(|error| WorkerTaskError::safe("读取 xAI 共享目录失败").with_source(error))
        })
    }
}

pub(super) struct XaiQuotaCatalogTask {
    accounts: Arc<dyn ProviderAccountStore>,
    quota: Arc<GrokCredentialQuotaService>,
    catalog: Arc<GrokCredentialCatalogService>,
    shared: Arc<GrokCatalogCache>,
    provider_kind: ProviderKind,
    last_periodic_refresh_at: Mutex<BTreeMap<ProviderAccountId, Instant>>,
}

impl ScheduledTask for XaiQuotaCatalogTask {
    fn run_cycle(&self, context: WorkerCycleContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            let cancellation = context.cancellation();
            let Some(accounts) = cancellation
                .run_until_cancelled(self.accounts.list_for_provider(&self.provider_kind, true))
                .await
            else {
                return Ok(());
            };
            let accounts = accounts
                .map_err(|source| WorkerTaskError::safe("账号列表读取失败").with_source(source))?;
            let mut failures = QuotaCatalogFailure::default();
            let now = SystemTime::now();
            let accounts = self.reserve_periodic_refreshes(accounts, now);
            for account in accounts
                .into_iter()
                .take_while(|_| !cancellation.is_cancelled())
            {
                match self
                    .quota
                    .synchronize_account(account.id(), cancellation)
                    .await
                {
                    Ok(()) | Err(GrokQuotaError::AccountUnavailable) => {}
                    Err(error) => {
                        failures.quota_failures = failures.quota_failures.saturating_add(1);
                        failures.first_quota_error.get_or_insert(error);
                    }
                }
            }
            let Some(catalog) = cancellation
                .run_until_cancelled(self.catalog.refresh_scheduled(&self.shared))
                .await
            else {
                return Ok(());
            };
            match catalog {
                Ok(()) | Err(GrokCredentialCatalogError::NoEligibleCredential) => {}
                Err(error) => failures.catalog_error = Some(error),
            }
            if failures.quota_failures == 0 && failures.catalog_error.is_none() {
                Ok(())
            } else {
                Err(WorkerTaskError::safe("额度或模型目录同步失败").with_source(failures))
            }
        })
    }
}

// 额度按账号批量执行，只保留首个失败及总数，目录失败独立保留，避免诊断随账号数增长
#[derive(Debug, Default)]
struct QuotaCatalogFailure {
    quota_failures: u64,
    first_quota_error: Option<GrokQuotaError>,
    catalog_error: Option<GrokCredentialCatalogError>,
}

impl std::fmt::Display for QuotaCatalogFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "quota failures={}", self.quota_failures)?;
        if let Some(error) = &self.first_quota_error {
            write!(formatter, "; first quota error: {error}")?;
        }
        if let Some(error) = &self.catalog_error {
            write!(formatter, "; catalog error: {error}")?;
        }
        Ok(())
    }
}

impl std::error::Error for QuotaCatalogFailure {}

impl XaiQuotaCatalogTask {
    fn reserve_periodic_refreshes(
        &self,
        accounts: Vec<ProviderAccount>,
        now: SystemTime,
    ) -> Vec<ProviderAccount> {
        let candidates = accounts
            .into_iter()
            .filter(|account| eligible_quota_worker_account(account, now))
            .collect::<Vec<_>>();
        let candidate_ids = candidates
            .iter()
            .map(|account| account.id().clone())
            .collect::<BTreeSet<_>>();
        let now = Instant::now();
        let mut last_periodic_refresh_at = self
            .last_periodic_refresh_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        last_periodic_refresh_at.retain(|account_id, _| candidate_ids.contains(account_id));
        candidates
            .into_iter()
            .filter(|account| {
                let due = last_periodic_refresh_at
                    .get(account.id())
                    .is_none_or(|last| {
                        now.saturating_duration_since(*last)
                            >= EXHAUSTED_QUOTA_REFRESH_RETRY_INTERVAL
                    });
                if due {
                    last_periodic_refresh_at.insert(account.id().clone(), now);
                }
                due
            })
            .collect()
    }
}

pub(super) fn eligible_quota_worker_account(account: &ProviderAccount, now: SystemTime) -> bool {
    account.authentication_kind() == crate::credential::XAI_AUTHENTICATION_KIND_OAUTH
        && account
            .access_token_expires_at()
            .is_some_and(|expires_at| expires_at > now)
        && account
            .quota()
            .exhaustion_refresh_due(now, EXHAUSTED_QUOTA_FALLBACK_RECHECK_INTERVAL)
}
