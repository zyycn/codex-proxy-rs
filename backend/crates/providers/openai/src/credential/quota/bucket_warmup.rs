//! 额度桶重置后的延迟预热、使用证据复核与一次性请求领取

use super::recovery::exhaustion_time;
use super::snapshot::BucketTimestamp;
use super::*;
use chrono::{DateTime, Utc};
use gateway_core::account::{QuotaBucketWarmup, QuotaWarmupStateUpdate};
use serde::{Deserialize, Serialize};

const SHORT_WINDOW_SECONDS: u64 = 5 * 60 * 60;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct BucketProgress {
    reset_at: Option<BucketTimestamp>,
    completed_reset_at: Option<BucketTimestamp>,
    last_warmup_at: Option<BucketTimestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    credit_reset: Option<CreditReset>,
    retry_at: Option<i64>,
    // 本登记周期内已观察到用量或触顶，用于识别上游提前重置后的归零快照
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
    // 与预热共用账号级领取版本，记录耗尽批次，不因刷新同一窗口或进程重启重放
    #[serde(skip_serializing_if = "Option::is_none")]
    credit_probe_exhausted_at_micros: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_redemption: Option<LastRedemption>,
    // 一次 /usage 返回整个账号的额度，所有长周期窗口共享复查时间
    #[serde(skip_serializing_if = "Option::is_none")]
    next_probe_at: Option<DateTime<Utc>>,
    #[serde(default)]
    buckets: BTreeMap<String, BucketProgress>,
}

fn enabled_windows<'a>(
    account: &'a ProviderAccount,
    snapshot: &'a CodexAccountQuotaSnapshot,
) -> impl Iterator<Item = (&'a CodexQuotaWindow, &'a str)> {
    snapshot
        .windows()
        .iter()
        .filter(|window| window.is_account_wide())
        .filter_map(|window| {
            let (_, settings) = account
                .quota_settings()
                .iter()
                .find(|(key, _)| *key == window.key())?;
            Some((window, settings.warmup.as_ref()?.model.as_str()))
        })
}

impl WarmupProgress {
    fn reconcile(&mut self, account: &ProviderAccount, snapshot: &CodexAccountQuotaSnapshot) {
        for (window, _) in enabled_windows(account, snapshot) {
            let progress = self.buckets.entry(window.key().to_owned()).or_default();
            let observed_reset = window.reset_at().map(BucketTimestamp);
            if let Some(reset) = progress.reset_at {
                // 上游系统级统一重置或在代理外提前重置不会经过 consume_reset_credit：
                // 本周期已观察到用量，而新快照在周期到期前显示归零且未触顶，
                // 说明周期已提前重开，从观测时刻起沿用既有延迟预热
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
        for (window, _) in enabled_windows(account, snapshot)
            .filter(|(w, _)| w.kind() == CodexQuotaWindowKind::Weekly)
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

    fn probe_due(
        &self,
        account: &ProviderAccount,
        snapshot: &CodexAccountQuotaSnapshot,
        now: DateTime<Utc>,
    ) -> bool {
        // 耗尽、暂停和已到期的非零窗口由额度同步任务复核，保留它的到期宽限期
        if !can_warm_up(account, now.into())
            || self.next_probe_at.is_some_and(|next| now < next)
            || snapshot
                .earliest_used_window_reset()
                .is_some_and(|reset| reset <= now)
        {
            return false;
        }
        // 仅更新套餐或具名桶也会推进展示快照时间，优先按通用额度的观测时间判断
        let observed = snapshot
            .quota()
            .observed_at()
            .unwrap_or(snapshot.observed_at());
        if now < DateTime::<Utc>::from(observed) + QuotaBucketWarmup::PROBE_INTERVAL {
            return false;
        }
        enabled_windows(account, snapshot).any(|(window, model)| {
            window
                .window_seconds()
                .is_some_and(|seconds| seconds > SHORT_WINDOW_SECONDS)
                && account.model_access().allows(model)
                && self.buckets.get(window.key()).is_some_and(|bucket| {
                    bucket.observed_used
                        && bucket.credit_reset.is_none()
                        && bucket.reset_at.is_some_and(|reset| reset.0 > now)
                })
        })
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
                (now.signed_duration_since(reset.0) >= QuotaBucketWarmup::RESET_DELAY
                    && progress
                        .retry_at
                        .is_none_or(|retry| now.timestamp() >= retry)
                    && account.model_access().allows(&warmup.model))
                .then(|| (key.to_owned(), warmup.model.clone(), reset))
            })
            .collect()
    }
}

fn can_warm_up(account: &ProviderAccount, now: SystemTime) -> bool {
    warmup::warmup_account_is_available(account)
        && !account.quota().is_exhausted()
        && !account.quota_paused()
        && access_token_is_current(account, now)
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
    pub(crate) async fn claim_credit_probe(
        &self,
        account: &ProviderAccount,
        snapshot_at: SystemTime,
    ) -> Result<bool, CodexCredentialQuotaError> {
        let Some((version, mut progress)) = self.read_warmup_progress(account).await? else {
            return Ok(false);
        };
        let exhausted_at = exhaustion_time(account.quota());
        if progress.credit_probe_exhausted_at_micros == Some(exhausted_at) {
            return Ok(false);
        }
        progress.credit_probe_exhausted_at_micros = Some(exhausted_at);
        let claimed = self
            .write_warmup_progress(account, snapshot_at, version, &progress)
            .await?;
        if !claimed {
            // 其他实例可能已刷新同一窗口，重新载入本地快照后再由选号判断资格
            self.read_snapshot_for(account).await?;
        }
        Ok(claimed)
    }

    // 最终准入未通过时还没有发出推理请求，只撤销当前耗尽批次的领取
    // 并发刷新可能更新快照或预热进度，按最新版本合并，不能写回领取前的整份进度
    pub(crate) async fn release_unadmitted_credit_probe(
        &self,
        original: &ProviderAccount,
    ) -> Result<(), CodexCredentialQuotaError> {
        let exhausted_at = exhaustion_time(original.quota());
        for attempt in 0..QUOTA_MERGE_ATTEMPTS {
            let account = self.quota_merge_account(original, attempt).await?;
            if !account.enabled()
                || !account.quota().is_exhausted()
                || exhaustion_time(account.quota()) != exhausted_at
            {
                return Ok(());
            }
            let Some((version, mut progress)) = self.read_warmup_progress(&account).await? else {
                return Ok(());
            };
            if progress.credit_probe_exhausted_at_micros != Some(exhausted_at) {
                return Ok(());
            }
            let Some(snapshot) = self.read_snapshot_for(&account).await? else {
                return Ok(());
            };
            progress.credit_probe_exhausted_at_micros = None;
            if self
                .write_warmup_progress(&account, snapshot.observed_at(), version, &progress)
                .await?
            {
                return Ok(());
            }
        }
        Err(CodexCredentialQuotaError::RevisionConflict)
    }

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
        snapshot_at: SystemTime,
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
                expected_quota_observed_at: Some(snapshot_at),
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
                .write_warmup_progress(&account, snapshot.observed_at(), version, &progress)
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
        let mut accounts = self.repository.list_for_provider(false).await?;
        accounts.retain(|account| {
            warmup::warmup_account_is_available(account) && account.quota_settings().has_warmup()
        });
        let mut probes_left = QuotaBucketWarmup::probe_budget(accounts.len());
        for account in accounts {
            match self
                .warmup_buckets_for_account(&account, now, &mut probes_left)
                .await
            {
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
        probes_left: &mut usize,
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
        let probe = due.is_empty()
            && *probes_left > 0
            && progress.probe_due(account, &snapshot, now)
            && self
                .cooldowns
                .read(account.id())
                .await
                .map_err(|error| CodexCredentialQuotaError::Store {
                    detail: error.to_string(),
                })?
                .is_none_or(|cooldown| !cooldown.scheduling_state().is_active(now.into()));
        if probe {
            // 与预热进度一起原子领取，失败、取消或重启后也要等到下一轮
            progress.next_probe_at = Some(now + QuotaBucketWarmup::PROBE_INTERVAL);
        }
        // 刷新失败或账号仍不可用时最多每五分钟复查，普通轮询不反复访问上游
        for (key, _, _) in &due {
            progress
                .buckets
                .get_mut(key)
                .expect("已登记额度桶")
                .retry_at = Some((now + QuotaBucketWarmup::RESET_DELAY).timestamp());
        }
        if progress != previous
            && !self
                .write_warmup_progress(account, snapshot.observed_at(), version, &progress)
                .await?
        {
            return Ok(None);
        }
        if due.is_empty() {
            if probe {
                *probes_left -= 1;
                // 本轮只更新额度，下一轮按快照的观测时间判断是否提前重置
                self.refresh_account(account.id()).await?;
            }
            return Ok(None);
        }
        self.refresh_account(account.id()).await?;
        let Some(current) = self.store.get_account(account.id()).await? else {
            return Ok(None);
        };
        if account.revision() != current.revision() || !can_warm_up(&current, SystemTime::now()) {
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
            current.model_access().allows(model)
                && progress.buckets.get(key).is_some_and(|bucket| {
                    bucket.reset_at == Some(*reset)
                        && enabled_windows(&current, &snapshot).any(|(window, configured_model)| {
                            configured_model == model
                                && window.key() == key
                                && !window.limit_reached()
                                && (bucket.credit_reset.is_none()
                                    || (window.reset_at().is_some()
                                        && window.used_percent() == Some(0.0)))
                        })
                })
        });
        let Some((_, model, _)) = selected else {
            self.write_warmup_progress(&current, snapshot.observed_at(), version, &progress)
                .await?;
            return Ok(None);
        };
        let client = self.global_profile_client().await?;
        let prompts = self.warmup_prompts(&current).await?;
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
            .write_warmup_progress(&current, snapshot.observed_at(), version, &progress)
            .await?
        {
            return Ok(None);
        }
        let succeeded = self.warmup_one(&current, model, &client, &prompts).await;
        if succeeded {
            self.record_scheduled_warmup_use(&current, Utc::now())
                .await?;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(Some(succeeded))
    }

    pub(super) async fn already_warmed(
        &self,
        account: &ProviderAccount,
        snapshot: &CodexAccountQuotaSnapshot,
        now: DateTime<Utc>,
    ) -> Result<bool, CodexCredentialQuotaError> {
        if !account.quota_settings().has_warmup() {
            return Ok(false);
        }
        let Some((_, progress)) = self.read_warmup_progress(account).await? else {
            return Ok(false);
        };
        let Some(last) = enabled_windows(account, snapshot)
            .filter_map(|(window, _)| progress.buckets.get(window.key())?.last_warmup_at)
            .max()
        else {
            return Ok(false);
        };
        // 成功的桶预热可能仍显示 0%，用实际发送时间判定是否在当前短窗口内
        // 缺少短窗口时只抑制紧邻的重复发送，周桶不能挡住整周定时预热
        Ok(
            now.signed_duration_since(last.0) < QuotaBucketWarmup::RESET_DELAY
                || snapshot.windows().iter().any(|window| {
                    window.is_account_wide()
                        && window.kind() == CodexQuotaWindowKind::ShortTerm
                        && window.reset_at().zip(window.window_seconds()).is_some_and(
                            |(end, seconds)| {
                                end > now
                                    && end - last.0 <= chrono::Duration::seconds(seconds as i64)
                            },
                        )
                }),
        )
    }

    pub(super) async fn record_scheduled_warmup_use(
        &self,
        original: &ProviderAccount,
        now: DateTime<Utc>,
    ) -> Result<(), CodexCredentialQuotaError> {
        if !original.quota_settings().has_warmup() {
            return Ok(());
        }
        for _ in 0..QUOTA_MERGE_ATTEMPTS {
            // 预热响应中的额度事件可能已推进账号版本，沿用发送前的账号会使进度写入始终冲突
            let Some(account) = self.store.get_account(original.id()).await? else {
                return Ok(());
            };
            if account.revision() != original.revision()
                || account.quota_settings() != original.quota_settings()
            {
                return Ok(());
            }
            let Some(snapshot) = self.read_snapshot_for(&account).await? else {
                return Ok(());
            };
            let Some((version, mut progress)) = self.read_warmup_progress(&account).await? else {
                return Ok(());
            };
            progress.reconcile(&account, &snapshot);
            for (window, _) in enabled_windows(&account, &snapshot) {
                progress
                    .buckets
                    .entry(window.key().to_owned())
                    .or_default()
                    .last_warmup_at = Some(BucketTimestamp(now));
            }
            progress.reconcile(&account, &snapshot);
            if self
                .write_warmup_progress(&account, snapshot.observed_at(), version, &progress)
                .await?
            {
                break;
            }
        }
        Ok(())
    }
}
