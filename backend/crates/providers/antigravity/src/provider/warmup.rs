//! 按部署时区领取定时任务，串行执行已确认的分组预热

use super::AntigravityProvider;
use futures::future::BoxFuture;
use gateway_core::{
    account::QuotaBucketWarmup,
    task::{ScheduledTask, WorkerCycleContext, WorkerTaskError},
    time::DeploymentTimeZone,
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

pub(super) struct WarmupTask {
    pub(super) provider: Arc<AntigravityProvider>,
    pub(super) timezone: DeploymentTimeZone,
}

impl ScheduledTask for WarmupTask {
    fn run_cycle(&self, context: WorkerCycleContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            context
                .cancellation()
                .run_until_cancelled(self.cycle())
                .await
                .unwrap_or(Ok(()))
        })
    }
}

impl WarmupTask {
    async fn cycle(&self) -> Result<(), WorkerTaskError> {
        let provider = &self.provider;
        let (scheduled, prompts, background_refresh) = provider
            .credentials
            .warmup_cycle(self.timezone, chrono::Utc::now())
            .await
            .map_err(|e| WorkerTaskError::safe("读取 Antigravity 预热策略失败").with_source(e))?;
        let mut accounts = if scheduled.is_empty() {
            provider
                .accounts
                .list_for_bucket_warmup(&provider.kind)
                .await
        } else {
            provider
                .accounts
                .list_for_provider(&provider.kind, false)
                .await
        }
        .map_err(|e| WorkerTaskError::safe("读取 Antigravity 预热账号失败").with_source(e))?;
        accounts.retain(crate::credential::quota::QuotaService::warmup_account_available);
        if accounts.is_empty() {
            return Ok(());
        }
        let ids = accounts.iter().map(|a| a.id().clone()).collect::<Vec<_>>();
        let observations = provider
            .accounts
            .get_quotas(&ids)
            .await
            .map_err(|e| WorkerTaskError::safe("读取 Antigravity 预热额度失败").with_source(e))?
            .into_iter()
            .map(|o| (o.account_id.clone(), o))
            .collect::<BTreeMap<_, _>>();
        let mut probes_left = QuotaBucketWarmup::probe_budget(
            accounts
                .iter()
                .filter(|a| a.quota_settings().has_warmup())
                .count(),
        );
        let mut warmed = 0;
        let mut failed = 0;
        for account in &accounts {
            let Some(observation) = observations.get(account.id()) else {
                continue;
            };
            let requests = match provider
                .quota
                .claim_warmups(
                    account,
                    observation,
                    &scheduled,
                    chrono::Utc::now(),
                    background_refresh,
                    &mut probes_left,
                )
                .await
            {
                Ok(requests) => requests,
                Err(error) => {
                    tracing::warn!(account_id = %account.id(), %error, "Antigravity 预热领取失败");
                    failed += 1;
                    continue;
                }
            };
            for (group, models) in requests {
                let prompt = prompts.choose(getrandom::u64().unwrap_or_default());
                for model in models {
                    match provider
                        .clone()
                        .dispatch_warmup(account, &model, prompt, &group)
                        .await
                    {
                        Ok(false) => continue,
                        Ok(true) => warmed += 1,
                        Err(error) => {
                            failed += 1;
                            tracing::warn!(account_id = %account.id(), %group, %error, "Antigravity 预热请求失败");
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    break;
                }
            }
        }
        if warmed + failed > 0 {
            tracing::info!(warmed, failed, "Antigravity 预热结束");
        }
        Ok(())
    }
}
