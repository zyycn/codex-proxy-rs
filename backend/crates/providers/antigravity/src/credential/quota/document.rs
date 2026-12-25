//! 套餐、独立额度桶及模型额度的持久事实与公共投影

use crate::transport::{
    Catalog,
    account::{Credit, License, ModelQuota, QuotaGroup, QuotaStatus, QuotaSummary, Tier},
};
use chrono::{DateTime, Utc};
use gateway_admin::model::provider_credentials::{
    ProviderQuota, ProviderQuotaCredits, ProviderQuotaWindow, QuotaLocalUsageAttribution,
    QuotaModelGroup,
};
use gateway_core::account::{AccountQuotaSignals, QuotaEvidence, QuotaState};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, SystemTime},
};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Document {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sampled_at: Option<SystemTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) credits_sampled_at: Option<SystemTime>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) group_denials: BTreeMap<String, super::groups::GroupDenial>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    usage_starts: BTreeMap<String, DateTime<Utc>>,
    pub(super) tier: Option<Tier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) plan_description: Option<String>,
    pub(super) summary: QuotaSummary,
    pub(super) models: BTreeMap<String, ModelQuota>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) bucket_models: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuotaFamily {
    Gemini,
    ThirdParty,
}

impl QuotaFamily {
    fn bucket(id: &str) -> Option<Self> {
        match id {
            "gemini-5h" | "gemini-weekly" => Some(Self::Gemini),
            "3p-5h" | "3p-weekly" => Some(Self::ThirdParty),
            _ => None,
        }
    }

    fn model(model: &crate::transport::Model) -> Option<Self> {
        let provider = model.0.get("modelProvider")?;
        match (provider.as_str(), provider.as_u64()) {
            (Some("GOOGLE"), _) | (_, Some(1)) => Some(Self::Gemini),
            (Some("ANTHROPIC" | "OPENAI"), _) | (_, Some(2 | 4)) => Some(Self::ThirdParty),
            _ => None,
        }
    }
}

// 只剥离与模型 ID 一致的推理档位，Orchestrator (Carbon) 等名称中的括号属于成员名
fn model_member_name<'a>(id: &str, name: &'a str) -> &'a str {
    if let Some((member, level)) = name
        .strip_suffix(')')
        .and_then(|name| name.rsplit_once(" ("))
        && matches!(level, "Low" | "Medium" | "High" | "XHigh")
        && id
            .rsplit_once('-')
            .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case(level))
    {
        return member;
    }
    name
}

impl QuotaGroup {
    // 上游在描述里逐项列出额度成员，名单不完整时无法给出可信的本地总量
    fn listed_models(&self, catalog: &Catalog) -> Option<BTreeSet<String>> {
        let members = self
            .description
            .as_deref()?
            .strip_prefix("Models within this group: ")?;
        let mut ids = BTreeSet::new();
        for member in members.split(',').map(str::trim) {
            if member.is_empty() {
                return None;
            }
            let mut matches = catalog
                .models
                .iter()
                .filter(|(id, model)| {
                    model.name() == member || model_member_name(id, model.name()) == member
                })
                .peekable();
            matches.peek()?;
            ids.extend(matches.map(|(id, _)| id.clone()));
        }
        Some(ids)
    }

    // AICode 分组文案是模型家族说明，不是 experience 成员清单。
    // 用已确认的桶标识和原生 provider 枚举归属，未知或混合分组不推断。
    fn usage_models(&self, catalog: &Catalog) -> Option<BTreeSet<String>> {
        if !catalog.route.is_projectless() {
            return self.listed_models(catalog);
        }
        let family = QuotaFamily::bucket(&self.buckets.first()?.bucket_id)?;
        if self
            .buckets
            .iter()
            .any(|bucket| QuotaFamily::bucket(&bucket.bucket_id) != Some(family))
        {
            return None;
        }
        let ids: BTreeSet<_> = catalog
            .models
            .iter()
            .filter(|(_, model)| QuotaFamily::model(model) == Some(family))
            .map(|(id, _)| id.clone())
            .collect();
        (!ids.is_empty()).then_some(ids)
    }
}

pub(super) fn bucket_models(
    summary: &QuotaSummary,
    catalog: &Catalog,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut buckets = BTreeMap::new();
    for group in &summary.groups {
        if let Some(ids) = group.usage_models(catalog) {
            for bucket in &group.buckets {
                buckets.insert(bucket.bucket_id.clone(), ids.clone());
            }
        }
    }
    buckets
}

impl ModelQuota {
    pub(crate) fn remaining(&self) -> Option<f64> {
        self.remaining_fraction
            .as_ref()
            .and_then(serde_json::Number::as_f64)
            .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
    }

    pub(super) fn current(&self, now: SystemTime) -> bool {
        self.reset_time
            .is_none_or(|reset| SystemTime::from(reset) > now)
    }

    fn exhaustion_deadline(&self, observed: SystemTime) -> Option<SystemTime> {
        self.reset_time
            .map(SystemTime::from)
            .or_else(|| observed.checked_add(super::QUOTA_RETRY_FALLBACK))
    }

    fn valid_until(&self, observed: SystemTime) -> Option<SystemTime> {
        let fresh_until = observed.checked_add(Duration::from_secs(600))?;
        let until = if self.remaining() == Some(0.0) {
            self.exhaustion_deadline(observed)
        } else {
            self.reset_time.map(SystemTime::from)
        };
        Some(until.map_or(fresh_until, |until| until.min(fresh_until)))
    }
}

impl Document {
    fn usage_since(
        &self,
        key: &str,
        quota: &ModelQuota,
        sampled: SystemTime,
    ) -> Option<DateTime<Utc>> {
        // 首次看到满额（含旧版快照）时，以这次完整采样为界，余额反馈不移动起点
        self.usage_starts
            .get(key)
            .copied()
            .or_else(|| (quota.remaining() == Some(1.0)).then(|| DateTime::from(sampled)))
    }

    pub(super) fn retain_usage_starts(
        &mut self,
        previous: &Self,
        sampled: SystemTime,
        at: SystemTime,
    ) {
        let old = previous
            .summary
            .groups
            .iter()
            .flat_map(|g| &g.buckets)
            .map(|b| (b.bucket_id.as_str(), &b.quota))
            .collect::<BTreeMap<_, _>>();
        let now = DateTime::<Utc>::from(at);
        for bucket in self.summary.groups.iter().flat_map(|g| &g.buckets) {
            let key = &bucket.bucket_id;
            let Some(prior) = old.get(key.as_str()) else {
                continue;
            };
            // 正常跨期沿用已知重置点，避免刷新延迟吞掉新一期的请求
            let start = if let Some(reset) = prior.reset_time.filter(|t| *t <= now) {
                Some(reset)
            } else if bucket.quota.remaining() == Some(1.0)
                && prior.remaining().is_some_and(|v| v < 1.0)
            {
                // 提前恢复满额时只截断当前桶，连续满额采样不重复清零
                Some(now)
            } else {
                previous.usage_since(key, prior, sampled)
            };
            if let Some(start) = start {
                self.usage_starts.insert(key.clone(), start);
            }
        }
    }

    pub(super) fn next_window_refresh(&self, version: SystemTime) -> Option<SystemTime> {
        // 给上游留出重置传播时间，拒绝记录合并不代表重新查询过额度
        const RESET_GRACE: Duration = Duration::from_secs(120);
        let sampled = self.sampled_at(version);
        self.summary
            .groups
            .iter()
            .flat_map(|group| &group.buckets)
            .filter(|bucket| bucket.quota.remaining().is_some_and(|v| v < 1.0))
            .filter_map(|bucket| {
                SystemTime::from(bucket.quota.reset_time?).checked_add(RESET_GRACE)
            })
            .filter(|due| *due > sampled)
            .min()
    }

    pub(super) fn from_cloud(
        (tier, plan_description): (Option<Tier>, Option<String>),
        catalog: &Catalog,
        mut summary: QuotaSummary,
    ) -> Result<Self, serde_json::Error> {
        for group in &mut summary.groups {
            group.buckets.retain(|bucket| !bucket.disabled);
        }
        let models = catalog
            .models
            .iter()
            .map(|(id, model)| {
                let quota = model
                    .0
                    .get("quotaInfo")
                    .filter(|v| !v.is_null())
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()?
                    .unwrap_or(ModelQuota {
                        remaining_fraction: None,
                        reset_time: None,
                    });
                Ok((id.clone(), quota))
            })
            .collect::<Result<_, serde_json::Error>>()?;
        Ok(Self {
            sampled_at: None,
            credits_sampled_at: None,
            group_denials: BTreeMap::new(),
            usage_starts: BTreeMap::new(),
            tier,
            plan_description,
            bucket_models: bucket_models(&summary, catalog),
            summary,
            models,
        })
    }

    pub(super) fn from_upstream(license: License, catalog: &Catalog, quota: QuotaStatus) -> Self {
        let models = quota
            .buckets
            .into_iter()
            .map(|bucket| (bucket.model.model_id, bucket.quota))
            .collect::<BTreeMap<_, _>>();
        let mut summary = quota.quota_summary;
        for group in &mut summary.groups {
            group.buckets.retain(|bucket| !bucket.disabled);
        }
        Self {
            sampled_at: None,
            credits_sampled_at: None,
            group_denials: BTreeMap::new(),
            usage_starts: BTreeMap::new(),
            tier: Some(Tier {
                id: license.user_tier,
                name: license.tier_display_name.clone(),
                available_credits: quota.available_credits,
            }),
            plan_description: Some(license.tier_display_name),
            bucket_models: bucket_models(&summary, catalog),
            summary,
            models: catalog
                .models
                .iter()
                .map(|(id, model)| {
                    let quota_id = model
                        .0
                        .get("modelId")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(id);
                    (
                        id.clone(),
                        models.get(quota_id).cloned().unwrap_or(ModelQuota {
                            remaining_fraction: None,
                            reset_time: None,
                        }),
                    )
                })
                .collect(),
        }
    }

    fn credit(&self) -> Option<&Credit> {
        self.tier
            .as_ref()?
            .available_credits
            .iter()
            .find(|c| c.is_google_one())
    }

    pub(super) fn replace_credit(&mut self, credit: Credit, at: SystemTime) -> bool {
        let Some(tier) = &mut self.tier else {
            return false;
        };
        tier.available_credits.retain(|c| !c.is_google_one());
        tier.available_credits.push(credit);
        self.credits_sampled_at = Some(at);
        true
    }

    pub(super) fn retain_newer_credits(&mut self, previous: &Self, at: SystemTime) {
        if let Some(sampled) = previous.credits_sampled_at.filter(|sampled| *sampled > at)
            && let Some(credit) = previous.credit()
        {
            self.replace_credit(credit.clone(), sampled);
        }
    }

    pub(super) fn can_use_credits(&self, enabled: bool) -> bool {
        enabled && self.credit().is_some_and(Credit::usable)
    }

    pub(super) fn access_with_credits(
        &self,
        state: QuotaState,
        enabled: bool,
        observed: SystemTime,
    ) -> QuotaState {
        if enabled && state.is_exhausted() && self.credit().is_some_and(Credit::usable) {
            QuotaState::credits_only(observed, state.reset_at())
                .with_exhaustion_deadline(state.exhaustion_deadline())
        } else {
            state
        }
    }
    pub(super) fn model_observation(
        &self,
        model: &str,
        use_credits: bool,
        observed_at: SystemTime,
        now: SystemTime,
    ) -> Option<gateway_admin::ports::provider::ProviderPeerModelQuota> {
        let sampled = self.sampled_at(observed_at);
        if let Some(raw) = self.model_group_block(model, sampled, now, false) {
            let credits = self.can_use_credits(use_credits);
            let denial = credits
                .then(|| self.model_group_block(model, sampled, now, true))
                .flatten();
            let block = denial.unwrap_or(raw);
            return Some(gateway_admin::ports::provider::ProviderPeerModelQuota {
                state: self.access_with_credits(
                    block.state(observed_at),
                    credits && denial.is_none(),
                    observed_at,
                ),
                valid_until: block.until,
            });
        }
        let observed_at = sampled;
        let quota = self.models.get(model)?;
        let valid_until = quota.valid_until(observed_at)?;
        if observed_at > now || valid_until <= now {
            return None;
        }
        let state = if quota.remaining()? == 0.0 {
            QuotaState::exhausted(
                QuotaEvidence::UsageLimitReached,
                observed_at,
                quota.reset_time.map(SystemTime::from),
            )
            .with_exhaustion_deadline(quota.exhaustion_deadline(observed_at))
        } else {
            QuotaState::allowed(observed_at)
        };
        Some(gateway_admin::ports::provider::ProviderPeerModelQuota {
            state: self.access_with_credits(state, use_credits, observed_at),
            valid_until,
        })
    }
    pub(super) fn plan_display(&self) -> Option<&str> {
        self.plan_description
            .as_deref()
            .filter(|value| !value.trim().is_empty())
    }

    pub(super) fn plan_type(&self) -> Option<String> {
        self.tier
            .as_ref()
            .map(|tier| tier.id.trim())
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    }

    pub(super) fn ungrouped_account_state(&self, now: SystemTime) -> QuotaState {
        // 上游没有分组时，只能根据目录中所有模型的额度决定整号状态
        if self
            .models
            .values()
            .any(|quota| quota.current(now) && quota.remaining().is_some_and(|v| v > 0.0))
        {
            QuotaState::allowed(now)
        } else if !self.models.is_empty()
            && self
                .models
                .values()
                .all(|quota| quota.current(now) && quota.remaining() == Some(0.0))
        {
            QuotaState::exhausted(
                QuotaEvidence::UsageLimitReached,
                now,
                self.models
                    .values()
                    .filter_map(|q| q.reset_time.map(SystemTime::from))
                    .min(),
            )
            .with_exhaustion_deadline(
                self.models
                    .values()
                    .filter_map(|q| q.exhaustion_deadline(now))
                    .min(),
            )
        } else {
            QuotaState::observed_unknown(now)
        }
    }

    pub(super) fn model_signals(
        &self,
        model: &str,
        use_credits: bool,
        observed: SystemTime,
        now: SystemTime,
    ) -> (bool, Option<AccountQuotaSignals>) {
        let observed = self.sampled_at(observed);
        if self
            .model_group_block(model, observed, now, self.can_use_credits(use_credits))
            .is_some()
        {
            return (true, None);
        }
        // 过时或已过重置点的百分比交回上游判定，避免旧快照永久挡住可用模型
        let Some(quota) = self.models.get(model).filter(|q| {
            observed <= now && q.valid_until(observed).is_some_and(|until| now < until)
        }) else {
            return (false, None);
        };
        let remaining = quota.remaining();
        let reset = quota.reset_time.map(SystemTime::from);
        (
            remaining == Some(0.0) && !(use_credits && self.credit().is_some_and(Credit::usable)),
            Some(AccountQuotaSignals::new(
                reset,
                remaining.map(|v| (v * 10_000.0).round() as u64),
            )),
        )
    }

    pub(super) fn project(&self, observed: SystemTime) -> ProviderQuota {
        let now = SystemTime::now();
        let mut windows = Vec::new();
        for group in &self.summary.groups {
            let denied_until = self.denial_until(group, now).map(DateTime::from);
            let group_id = group.buckets.first().map(|b| {
                b.bucket_id
                    .strip_suffix(&format!("-{}", b.window))
                    .unwrap_or(&b.bucket_id)
                    .to_owned()
            });
            for bucket in &group.buckets {
                let (seconds, label, kind) = match bucket.window.as_str() {
                    "5h" => (Some(18_000), "5 小时额度", "shortTerm"),
                    "weekly" => (Some(604_800), "周额度", "shortTerm"),
                    _ => (None, bucket.display_name.as_str(), "other"),
                };
                let used = bucket.quota.remaining().map(|v| (1.0 - v) * 100.0);
                windows.push(ProviderQuotaWindow {
                    upstream: None,
                    key: bucket.bucket_id.clone(),
                    group: kind.into(),
                    label: label.into(),
                    limit_id: group_id.clone(),
                    limit_name: Some(group.display_name.clone()),
                    role: None,
                    local_usage_attribution: self.bucket_models.get(&bucket.bucket_id).map_or(
                        QuotaLocalUsageAttribution::Unavailable,
                        |ids| {
                            QuotaLocalUsageAttribution::Models(QuotaModelGroup {
                                ids: ids.clone(),
                                usage_since: self.usage_since(
                                    &bucket.bucket_id,
                                    &bucket.quota,
                                    self.sampled_at(observed),
                                ),
                                denied_until,
                            })
                        },
                    ),
                    window_seconds: seconds,
                    used_percent: used,
                    reset_at: bucket.quota.reset_time,
                    limit_reached: used == Some(100.0),
                    local_usage: None,
                    provider_data: None,
                });
            }
        }
        ProviderQuota {
            credits: self.credit().map(|credit| ProviderQuotaCredits {
                has_credits: credit.usable(),
                unlimited: false,
                balance: credit.balance().map(|v| v.to_string()),
            }),
            limit_reached: self
                .account_state(observed, now, false)
                .is_exhausted_at(now),
            plan_type: self.plan_type(),
            plan_type_display: self.plan_display().map(str::to_owned),
            observed_at: Some(DateTime::<Utc>::from(self.sampled_at(observed))),
            windows,
            ..Default::default()
        }
    }
}
