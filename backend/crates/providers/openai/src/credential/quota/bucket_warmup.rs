//! 额度桶重置后的延迟预热、使用证据复核和持久化领取

use super::snapshot::BucketTimestamp;
use super::*;
use chrono::{DateTime, Utc};
use gateway_core::account::QuotaWarmupStateUpdate;
use serde::{Deserialize, Serialize};

const RESET_WARMUP_DELAY_SECONDS: i64 = 5 * 60;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct BucketProgress {
    reset_at: Option<BucketTimestamp>,
    completed_reset_at: Option<BucketTimestamp>,
    last_warmup_at: Option<BucketTimestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    credit_reset: Option<CreditReset>,
    retry_at: Option<i64>,
    // 本登记周期内已观察到用量或触顶；用于被动识别上游提前重置后的归零快照
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    observed_used: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CreditReset {
    started_at: DateTime<Utc>,
    previous_window_end: Option<BucketTimestamp>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LastRedemption {
    request_id: String,
    credit_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct WarmupProgress {
    #[serde(skip_serializing_if = "Option::is_none")]
    last_redemption: Option<LastRedemption>,
    #[serde(default)]
    buckets: BTreeMap<String, BucketProgress>,
}

fn enabled_windows<'a>(
    account: &'a ProviderAccount,
    snapshot: &'a CodexAccountQuotaSnapshot,
) -> impl Iterator<Item = &'a CodexQuotaWindow> {
    snapshot.windows().iter().filter(|window| {
        window.is_account_wide()
            && account
                .quota_settings()
                .iter()
                .any(|(key, settings)| key == window.key() && settings.warmup.is_some())
    })
}

impl WarmupProgress {
    fn reconcile(&mut self, account: &ProviderAccount, snapshot: &CodexAccountQuotaSnapshot) {
        for window in enabled_windows(account, snapshot) {
            let progress = self.buckets.entry(window.key().to_owned()).or_default();
            let observed_reset = window.reset_at().map(BucketTimestamp);
            if let Some(reset) = progress.reset_at {
                // 上游系统级统一重置或在代理外提前重置不会经过 consume_reset_credit：
                // 本周期已观察到用量，而新快照在周期到期前显示归零且未触顶，
                // 说明周期已提前重开，把边界被动改锚到观测时刻，沿用既有延迟预热
                if progress.credit_reset.is_none()
                    && progress.observed_used
                    && window.used_percent() == Some(0.0)
                    && !window.limit_reached()
                {
                    let observed_at = DateTime::<Utc>::from(snapshot.observed_at());
                    if observed_at < reset.0 {
                        progress.reset_at = Some(BucketTimestamp(observed_at));
                        progress.retry_at = None;
                        progress.observed_used = false;
                        continue;
                    }
                }
                let last_use = snapshot
                    .last_used_at
                    .get(window.source())
                    .copied()
                    .into_iter()
                    .chain(progress.last_warmup_at)
                    .max();
                let observed_at = DateTime::<Utc>::from(snapshot.observed_at());
                let used_after_reset = last_use.is_some_and(|used| match &progress.credit_reset {
                    Some(credit) => used.0 >= credit.started_at,
                    None => used >= reset,
                });
                let previous_end = progress
                    .credit_reset
                    .as_ref()
                    .and_then(|credit| credit.previous_window_end)
                    .unwrap_or(reset);
                let newly_used = used_after_reset
                    || (observed_reset.is_some_and(|next| next > previous_end)
                        && observed_at >= reset.0
                        && window.used_percent().is_some_and(|used| used > 0.0));
                if newly_used {
                    progress.complete(reset);
                } else {
                    progress.observed_used = progress.observed_used
                        || window.limit_reached()
                        || window.used_percent().is_some_and(|used| used > 0.0);
                }
            }
            // 空闲桶的 resetAt 可能随查询滚动；已登记的本轮边界不能被新查询推迟
            if progress.reset_at.is_none()
                && let Some(reset) = observed_reset
                && progress
                    .completed_reset_at
                    .is_none_or(|completed| reset > completed)
            {
                progress.reset_at = Some(reset);
                progress.retry_at = None;
                progress.observed_used =
                    window.limit_reached() || window.used_percent().is_some_and(|used| used > 0.0);
            }
        }
    }

    fn register_weekly_reset(
        &mut self,
        account: &ProviderAccount,
        snapshot: &CodexAccountQuotaSnapshot,
        started_at: DateTime<Utc>,
        confirmed_at: DateTime<Utc>,
    ) -> bool {
        let mut registered = false;
        for window in
            enabled_windows(account, snapshot).filter(|w| w.kind() == CodexQuotaWindowKind::Weekly)
        {
            let bucket = self.buckets.entry(window.key().to_owned()).or_default();
            bucket.reset_at = Some(BucketTimestamp(confirmed_at));
            bucket.retry_at = None;
            bucket.observed_used = false;
            bucket.credit_reset = Some(CreditReset {
                started_at,
                previous_window_end: window.reset_at().map(BucketTimestamp),
            });
            registered = true;
        }
        registered
    }

    fn due(
        &self,
        account: &ProviderAccount,
        now: DateTime<Utc>,
    ) -> Vec<(String, String, BucketTimestamp)> {
        account
            .quota_settings()
            .iter()
            .filter_map(|(key, settings)| {
                let warmup = settings.warmup.as_ref()?;
                let progress = self.buckets.get(key)?;
                let reset = progress.reset_at?;
                (now.signed_duration_since(reset.0)
                    >= chrono::Duration::seconds(RESET_WARMUP_DELAY_SECONDS)
                    && progress
                        .retry_at
                        .is_none_or(|retry| now.timestamp() >= retry)
                    && account.model_access().allows(&warmup.model))
                .then(|| (key.to_owned(), warmup.model.clone(), reset))
            })
            .collect()
    }
}

impl BucketProgress {
    fn complete(&mut self, reset: BucketTimestamp) {
        self.completed_reset_at = Some(self.completed_reset_at.map_or(reset, |old| old.max(reset)));
        self.reset_at = None;
        self.credit_reset = None;
        self.retry_at = None;
        self.observed_used = false;
    }
}

impl CodexCredentialQuotaService {
    async fn read_warmup_progress(
        &self,
        account: &ProviderAccount,
    ) -> Result<Option<(u64, WarmupProgress)>, CodexCredentialQuotaError> {
        self.store
            .load_quota_warmup_state(account)
            .await?
            .map(|stored| {
                serde_json::from_value(Value::Object(stored.data))
                    .map(|progress| (stored.version, progress))
                    .map_err(|_| CodexCredentialQuotaError::InvalidCredentialData)
            })
            .transpose()
    }

    async fn write_warmup_progress(
        &self,
        account: &ProviderAccount,
        snapshot: &CodexAccountQuotaSnapshot,
        version: u64,
        progress: &WarmupProgress,
    ) -> Result<bool, CodexCredentialQuotaError> {
        let data = serde_json::to_value(progress)
            .map_err(|_| CodexCredentialQuotaError::InvalidCredentialData)?;
        Ok(self
            .store
            .compare_and_swap_quota_warmup_state(QuotaWarmupStateUpdate {
                account,
                expected_version: version,
                expected_quota_observed_at: Some(snapshot.observed_at()),
                data: data
                    .as_object()
                    .cloned()
                    .ok_or(CodexCredentialQuotaError::InvalidCredentialData)?,
            })
            .await?)
    }

    pub(super) async fn register_weekly_reset(
        &self,
        original: &ProviderAccount,
        started_at: DateTime<Utc>,
        request_id: Uuid,
        credit_id: Option<&str>,
    ) -> Result<(), CodexCredentialQuotaError> {
        if !original.quota_settings().has_warmup() {
            return Ok(());
        }
        let request_id = request_id.to_string();
        let confirmed_at = Utc::now();
        for _ in 0..QUOTA_MERGE_ATTEMPTS {
            let Some(account) = self.store.get_account(original.id()).await? else {
                return Ok(());
            };
            if account.revision() != original.revision()
                || !warmup::warmup_account_is_available(&account)
            {
                return Ok(());
            }
            let Some(snapshot) = self.read_snapshot_for(&account).await? else {
                return Ok(());
            };
            let Some((version, mut progress)) = self.read_warmup_progress(&account).await? else {
                return Ok(());
            };
            if progress.last_redemption.as_ref().is_some_and(|last| {
                last.request_id == request_id
                    || (credit_id.is_some() && last.credit_id.as_deref() == credit_id)
            }) {
                return Ok(());
            }
            if !progress.register_weekly_reset(&account, &snapshot, started_at, confirmed_at) {
                return Ok(());
            }
            progress.last_redemption = Some(LastRedemption {
                request_id: request_id.clone(),
                credit_id: credit_id.map(str::to_owned),
            });
            if self
                .write_warmup_progress(&account, &snapshot, version, &progress)
                .await?
            {
                return Ok(());
            }
        }
        Err(CodexCredentialQuotaError::RevisionConflict)
    }

    /// 与 Cron 共用同一受租约保护的 worker，每次周期独立于全局 Cron 开关
    pub async fn execute_bucket_warmup_at(
        &self,
        now: DateTime<Utc>,
    ) -> Result<CodexWarmupSummary, CodexCredentialQuotaError> {
        let mut summary = CodexWarmupSummary::default();
        for account in self.repository.list_for_provider(false).await? {
            if !warmup::warmup_account_is_available(&account)
                || !account.quota_settings().has_warmup()
            {
                continue;
            }
            match self.warmup_buckets_for_account(&account, now).await {
                Ok(Some(true)) => summary.warmed_up += 1,
                Ok(Some(false)) => summary.failed += 1,
                Ok(None) => {}
                Err(error) => {
                    summary.failed += 1;
                    tracing::warn!(account_id = %account.id(), error = %error, "OpenAI quota bucket warmup check failed");
                }
            }
        }
        Ok(summary)
    }

    async fn warmup_buckets_for_account(
        &self,
        account: &ProviderAccount,
        now: DateTime<Utc>,
    ) -> Result<Option<bool>, CodexCredentialQuotaError> {
        let Some(snapshot) = self.read_snapshot_for(account).await? else {
            return Ok(None);
        };
        let Some((version, mut progress)) = self.read_warmup_progress(account).await? else {
            return Ok(None);
        };
        let previous = progress.clone();
        progress.reconcile(account, &snapshot);
        let due = progress.due(account, now);
        // 刷新失败或账号仍不可用时最多每五分钟复查，普通轮询不反复访问上游
        for (key, _, _) in &due {
            progress
                .buckets
                .get_mut(key)
                .expect("已登记额度桶")
                .retry_at = Some(now.timestamp() + RESET_WARMUP_DELAY_SECONDS);
        }
        if progress != previous
            && !self
                .write_warmup_progress(account, &snapshot, version, &progress)
                .await?
        {
            return Ok(None);
        }
        if due.is_empty() {
            return Ok(None);
        }
        self.refresh_account(account.id()).await?;
        let Some(current) = self.store.get_account(account.id()).await? else {
            return Ok(None);
        };
        if account.revision() != current.revision()
            || !warmup::warmup_account_is_available(&current)
            || current.quota().is_exhausted()
            || current.quota_paused()
            || !access_token_is_current(&current, SystemTime::now())
        {
            return Ok(None);
        }
        let Some(snapshot) = self.read_snapshot_for(&current).await? else {
            return Ok(None);
        };
        let Some((version, mut progress)) = self.read_warmup_progress(&current).await? else {
            return Ok(None);
        };
        progress.reconcile(&current, &snapshot);
        let selected = due.iter().find(|(key, model, reset)| {
            current
                .quota_settings()
                .iter()
                .any(|(current_key, settings)| {
                    current_key == key
                        && settings
                            .warmup
                            .as_ref()
                            .is_some_and(|warmup| warmup.model == *model)
                })
                && progress.buckets.get(key).is_some_and(|bucket| {
                    bucket.reset_at == Some(*reset)
                        && snapshot.windows().iter().any(|window| {
                            window.is_account_wide()
                                && window.key() == key
                                && !window.limit_reached()
                                && (bucket.credit_reset.is_none()
                                    || (window.reset_at().is_some()
                                        && window.used_percent() == Some(0.0)))
                        })
                })
                && current.model_access().allows(model)
        });
        let Some((_, model, _)) = selected else {
            self.write_warmup_progress(&current, &snapshot, version, &progress)
                .await?;
            return Ok(None);
        };
        let client = self.global_profile_client().await?;
        // 先持久化领取再发请求；超时、取消或重启后不重放结果不明的推理
        // 通用窗口共享请求用量，同批到期窗口只发一次轻量请求
        for (key, _, reset) in &due {
            if let Some(bucket) = progress.buckets.get_mut(key)
                && bucket.reset_at == Some(*reset)
            {
                bucket.complete(*reset);
            }
        }
        if !self
            .write_warmup_progress(&current, &snapshot, version, &progress)
            .await?
        {
            return Ok(None);
        }
        let succeeded = self.warmup_one(&current, model, &client).await;
        if succeeded {
            self.record_scheduled_warmup_use(&current, Utc::now())
                .await?;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(Some(succeeded))
    }

    pub(super) async fn record_scheduled_warmup_use(
        &self,
        account: &ProviderAccount,
        now: DateTime<Utc>,
    ) -> Result<(), CodexCredentialQuotaError> {
        if !account.quota_settings().has_warmup() {
            return Ok(());
        }
        for _ in 0..QUOTA_MERGE_ATTEMPTS {
            let Some(snapshot) = self.read_snapshot_for(account).await? else {
                return Ok(());
            };
            let Some((version, mut progress)) = self.read_warmup_progress(account).await? else {
                return Ok(());
            };
            progress.reconcile(account, &snapshot);
            for window in enabled_windows(account, &snapshot) {
                progress
                    .buckets
                    .entry(window.key().to_owned())
                    .or_default()
                    .last_warmup_at = Some(BucketTimestamp(now));
            }
            progress.reconcile(account, &snapshot);
            if self
                .write_warmup_progress(account, &snapshot, version, &progress)
                .await?
            {
                break;
            }
        }
        Ok(())
    }
}
