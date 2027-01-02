//! 按账号和上游模型组归并定时与重置预热，发送前持久领取本轮

use super::{
    document::Document,
    service::{QuotaService, parse, unavailable},
};
use crate::{
    credential::oauth::error,
    transport::account::{QuotaBucket, QuotaGroup},
};
use chrono::{DateTime, TimeDelta, Utc};
use gateway_admin::ports::provider::{ProviderAdminError, ProviderAdminErrorKind as Kind};
use gateway_core::account::{
    CredentialState, ProviderAccount, QuotaBucketWarmup, QuotaObservation, QuotaWarmupStateUpdate,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::SystemTime,
};

#[derive(Default, Deserialize, Serialize, PartialEq, Clone)]
#[serde(default)]
struct Progress {
    // 满额的空闲窗口可能在每次查询时向后滑动，保留首次登记的边界
    pending: BTreeMap<String, DateTime<Utc>>,
    consumed: BTreeMap<String, DateTime<Utc>>,
    groups: BTreeMap<String, Claim>,
    observed_used: BTreeSet<String>,
    retry_at: BTreeMap<String, DateTime<Utc>>,
    next_probe_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize, Serialize, PartialEq, Clone)]
struct Claim {
    at: DateTime<Utc>,
    until: DateTime<Utc>,
}

impl Progress {
    fn complete(&mut self, id: &str) {
        if let Some(reset) = self.pending.remove(id) {
            self.consumed.insert(id.to_owned(), reset);
        }
        self.observed_used.remove(id);
        self.retry_at.remove(id);
    }

    // 只有完整额度查询才能证明提前归零，积分变动和拒绝反馈不改变采样时间
    fn observe(&mut self, bucket: &QuotaBucket, key: &str, sampled: DateTime<Utc>) {
        let id = &bucket.bucket_id;
        let remaining = bucket.quota.remaining();
        if let Some(reset) = bucket.quota.reset_time
            && self.consumed.get(id).is_none_or(|last| reset > *last)
        {
            self.pending
                .entry(id.clone())
                .and_modify(|at| *at = (*at).min(reset))
                .or_insert(reset);
        }
        let Some(&reset) = self.pending.get(id) else {
            return;
        };
        if self.groups.get(key).is_some_and(|claim| claim.at >= reset)
            || (sampled >= reset
                && bucket.quota.reset_time.is_some_and(|next| next > reset)
                && remaining.is_some_and(|r| r < 1.0))
        {
            self.complete(id);
        } else if remaining.is_some_and(|r| r < 1.0) {
            self.observed_used.insert(id.clone());
        } else if sampled < reset && remaining == Some(1.0) && self.observed_used.remove(id) {
            self.pending.insert(id.clone(), sampled);
            self.retry_at.remove(id);
        }
    }
}

impl Document {
    pub(super) fn can_warm_group(&self, model: &str, key: &str, now: SystemTime) -> bool {
        self.group_for(model).is_some_and(|group| {
            Self::key(group) == Some(key)
                && !group.buckets.iter().any(|bucket| {
                    bucket.window == "5h"
                        && bucket.quota.remaining().is_some_and(|v| v < 1.0)
                        && bucket
                            .quota
                            .reset_time
                            .is_some_and(|reset| SystemTime::from(reset) > now)
                })
        })
    }
}

struct Plan<'a> {
    account: &'a ProviderAccount,
    document: Document,
    observed: SystemTime,
    now: DateTime<Utc>,
    scheduled: &'a [String],
}

impl Plan<'_> {
    fn allowed(&self, key: &str, model: &str) -> bool {
        let now = SystemTime::from(self.now);
        self.account.model_access().allows(model)
            && self.document.can_warm_group(model, key, now)
            && self
                .document
                .limit_until(model, self.account.quota_settings(), now)
                .is_none()
            && !self
                .document
                .model_signals(model, false, self.observed, now)
                .0
    }

    fn reconcile(&self, progress: &mut Progress) {
        let enabled = |id: &str| {
            self.account
                .quota_settings()
                .get(id)
                .is_some_and(|s| s.warmup.is_some())
        };
        progress.pending.retain(|id, _| enabled(id));
        progress.observed_used.retain(|id| enabled(id));
        progress.retry_at.retain(|id, _| enabled(id));
        let sampled = DateTime::from(self.document.sampled_at(self.observed));
        for group in &self.document.summary.groups {
            let Some(key) = Document::key(group) else {
                continue;
            };
            for bucket in &group.buckets {
                if enabled(&bucket.bucket_id) {
                    progress.observe(bucket, key, sampled);
                }
            }
        }
    }

    fn enabled_buckets(&self) -> impl Iterator<Item = (&QuotaGroup, &QuotaBucket)> {
        self.document.summary.groups.iter().flat_map(move |group| {
            group.buckets.iter().filter_map(move |bucket| {
                let settings = self.account.quota_settings().get(&bucket.bucket_id)?;
                let model = &settings.warmup.as_ref()?.model;
                (self.account.model_access().allows(model)
                    && self
                        .document
                        .group_for(model)
                        .is_some_and(|g| Document::key(g) == Document::key(group)))
                .then_some((group, bucket))
            })
        })
    }

    fn due(&self, progress: &Progress) -> BTreeSet<String> {
        self.enabled_buckets()
            .filter_map(|(_, bucket)| {
                let id = &bucket.bucket_id;
                let reset = progress.pending.get(id)?;
                (self.now.signed_duration_since(*reset) >= QuotaBucketWarmup::RESET_DELAY
                    && progress.retry_at.get(id).is_none_or(|at| self.now >= *at))
                .then(|| id.clone())
            })
            .collect()
    }

    fn probe_due(&self, progress: &Progress) -> bool {
        let sampled = DateTime::<Utc>::from(self.document.sampled_at(self.observed));
        if self.account.quota().is_exhausted()
            || progress.next_probe_at.is_some_and(|next| self.now < next)
            || self.now.signed_duration_since(sampled) < QuotaBucketWarmup::PROBE_INTERVAL
        {
            return false;
        }
        // 已用窗口到期后由常规额度任务复查，避免抢在上游重置传播前重复查询
        if self
            .document
            .summary
            .groups
            .iter()
            .flat_map(|g| &g.buckets)
            .any(|b| {
                b.quota.remaining().is_some_and(|r| r < 1.0)
                    && b.quota.reset_time.is_some_and(|end| end <= self.now)
            })
        {
            return false;
        }
        self.enabled_buckets().any(|(group, bucket)| {
            let id = &bucket.bucket_id;
            bucket.window == "weekly"
                && progress.observed_used.contains(id)
                && progress
                    .pending
                    .get(id)
                    .is_some_and(|reset| *reset > self.now)
                && self.document.denial_until(group, self.now.into()).is_none()
        })
    }

    fn candidates(
        &self,
        group: &QuotaGroup,
        key: &str,
        progress: &mut Progress,
        verified: &BTreeSet<String>,
    ) -> Option<(Vec<String>, DateTime<Utc>)> {
        let mut models = Vec::new();
        let mut since = None;
        let mut due = Vec::new();
        let previous = progress.groups.get(key);
        for bucket in &group.buckets {
            let id = &bucket.bucket_id;
            let Some(config) = self
                .account
                .quota_settings()
                .get(id)
                .and_then(|s| s.warmup.as_ref())
            else {
                continue;
            };
            let Some(&reset) = progress.pending.get(id) else {
                continue;
            };
            if verified.contains(id)
                && self.now.signed_duration_since(reset) >= QuotaBucketWarmup::RESET_DELAY
                && self.allowed(key, &config.model)
            {
                if !models.contains(&config.model) {
                    models.push(config.model.clone());
                }
                due.push(id.clone());
                since = Some(since.map_or(reset, |t: DateTime<Utc>| t.max(reset)));
            }
        }
        let short_reset = group
            .buckets
            .iter()
            .find(|b| b.window == "5h")
            .and_then(|b| b.quota.reset_time);
        // 已核实的新一轮重置可能早于旧的短窗截止时间，旧领取只抑制同轮请求
        if due.is_empty()
            && previous.is_some_and(|claim| {
                claim.until > self.now
                    && !short_reset.is_some_and(|t| t > claim.at && t <= self.now)
            })
        {
            return None;
        }
        for model in self.scheduled {
            if self.allowed(key, model) && !models.contains(model) {
                models.push(model.clone());
            }
        }
        if models.is_empty() {
            return None;
        }
        for id in due {
            progress.complete(&id);
        }
        let start = short_reset
            .map(|end| {
                if end <= self.now {
                    end
                } else {
                    end - TimeDelta::hours(5)
                }
            })
            .unwrap_or_else(|| DateTime::from(self.document.sampled_at(self.observed)));
        Some((models, since.unwrap_or(start)))
    }
}

impl QuotaService {
    /// 只在领取成功后返回可发出的模型。失败或取消时不重放结果不明的请求
    pub(crate) async fn claim_warmups(
        &self,
        account: &ProviderAccount,
        observation: &QuotaObservation,
        scheduled: &[String],
        now: DateTime<Utc>,
        background_refresh: bool,
        probes_left: &mut usize,
    ) -> Result<Vec<(String, Vec<String>)>, ProviderAdminError> {
        if !Self::warmup_account_available(account)
            || account.revision() != observation.expected_revision
            || account.id() != &observation.account_id
        {
            return Ok(Vec::new());
        }
        let mut plan = Plan {
            account,
            document: parse(observation)?,
            scheduled,
            observed: observation.observed_at,
            now,
        };
        let Some((mut version, mut progress)) = self.read_progress(account).await? else {
            return Ok(Vec::new());
        };
        let mut original = progress.clone();
        plan.reconcile(&mut progress);
        let due = plan.due(&progress);
        let probe =
            background_refresh && due.is_empty() && *probes_left > 0 && plan.probe_due(&progress);
        let current;
        if background_refresh && (!due.is_empty() || probe) {
            // 先登记间隔再查询，单账号多组共用查询，失败或重启不密集复查
            if probe {
                progress.next_probe_at = Some(now + QuotaBucketWarmup::PROBE_INTERVAL);
            }
            for id in &due {
                progress
                    .retry_at
                    .insert(id.clone(), now + QuotaBucketWarmup::RESET_DELAY);
            }
            if !self.save_progress(&plan, version, &progress).await? {
                return Ok(Vec::new());
            }
            if probe {
                *probes_left -= 1;
            }
            self.refresh(account.id()).await?;
            if probe && scheduled.is_empty() {
                return Ok(Vec::new());
            }

            // 全量刷新会同时更新账号额度与版本，按刷新后的状态复核并领取
            let Some((latest, fresh)) = self.reloaded_account(account).await? else {
                return Ok(Vec::new());
            };
            current = latest;
            let Some((updated_version, updated)) = self.read_progress(&current).await? else {
                return Ok(Vec::new());
            };
            if updated != progress {
                return Ok(Vec::new());
            }
            version = updated_version;
            original = updated;
            plan = Plan {
                account: &current,
                document: parse(&fresh)?,
                observed: fresh.observed_at,
                scheduled,
                now,
            };
            plan.reconcile(&mut progress);
        }
        let requests = self.group_requests(&plan, &mut progress, &due).await?;
        if original != progress && !self.save_progress(&plan, version, &progress).await? {
            return Ok(Vec::new());
        }
        Ok(requests)
    }

    pub(crate) fn warmup_account_available(account: &ProviderAccount) -> bool {
        account.authentication_kind() == "oauth"
            && account.effectively_enabled()
            && !account.quota_paused()
            && matches!(
                account.credential_state(),
                CredentialState::Ready | CredentialState::Unknown
            )
    }

    async fn reloaded_account(
        &self,
        account: &ProviderAccount,
    ) -> Result<Option<(ProviderAccount, QuotaObservation)>, ProviderAdminError> {
        let Some(current) = self
            .accounts
            .get_account(account.id())
            .await
            .map_err(unavailable)?
        else {
            return Ok(None);
        };
        if !Self::warmup_account_available(&current)
            || current.revision() != account.revision()
            || current.quota_settings() != account.quota_settings()
            || current.plan_type() != account.plan_type()
        {
            return Ok(None);
        }
        let fresh = self
            .accounts
            .get_quotas(std::slice::from_ref(account.id()))
            .await
            .map_err(unavailable)?
            .into_iter()
            .find(|o| o.account_id == *account.id() && o.expected_revision == current.revision());
        Ok(fresh.map(|observation| (current, observation)))
    }

    async fn group_requests(
        &self,
        plan: &Plan<'_>,
        progress: &mut Progress,
        due: &BTreeSet<String>,
    ) -> Result<Vec<(String, Vec<String>)>, ProviderAdminError> {
        let now = plan.now;
        let document = &plan.document;
        let mut requests = Vec::new();
        for group in &document.summary.groups {
            let Some(key) = Document::key(group) else {
                continue;
            };
            let Some(ids) = document.bucket_models.get(key) else {
                continue;
            };
            let Some((models, since)) = plan.candidates(group, key, progress, due) else {
                continue;
            };
            let members = ids.iter().cloned().collect::<Vec<_>>();
            if self
                .accounts
                .models_used_since(plan.account.id(), &members, since.into())
                .await
                .map_err(unavailable)?
            {
                continue;
            }
            let until = group
                .buckets
                .iter()
                .find(|b| b.window == "5h")
                .and_then(|b| b.quota.reset_time)
                .filter(|t| *t > now)
                .unwrap_or(now + TimeDelta::hours(5));
            progress
                .groups
                .insert(key.to_owned(), Claim { at: now, until });
            requests.push((key.to_owned(), models));
        }
        Ok(requests)
    }

    async fn read_progress(
        &self,
        account: &ProviderAccount,
    ) -> Result<Option<(u64, Progress)>, ProviderAdminError> {
        let Some(saved) = self
            .accounts
            .load_quota_warmup_state(account)
            .await
            .map_err(unavailable)?
        else {
            return Ok(None);
        };
        let progress = serde_json::from_value(serde_json::Value::Object(saved.data))
            .map_err(|e| error(Kind::Internal).with_source(e))?;
        Ok(Some((saved.version, progress)))
    }

    async fn save_progress(
        &self,
        plan: &Plan<'_>,
        version: u64,
        progress: &Progress,
    ) -> Result<bool, ProviderAdminError> {
        let data =
            serde_json::to_value(progress).map_err(|e| error(Kind::Internal).with_source(e))?;
        let serde_json::Value::Object(data) = data else {
            return Err(error(Kind::Internal));
        };
        self.accounts
            .compare_and_swap_quota_warmup_state(QuotaWarmupStateUpdate {
                account: plan.account,
                expected_version: version,
                expected_quota_observed_at: Some(plan.observed),
                data,
            })
            .await
            .map_err(unavailable)
    }
}
