//! 按上游额度组归集窗口、模型快照和实际请求的额度拒绝

use super::document::Document;
use crate::transport::account::{ModelQuota, QuotaGroup};
use gateway_core::account::{QuotaEvidence, QuotaState};
use serde::{Deserialize, Serialize};
use std::time::SystemTime;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct GroupDenial {
    at: SystemTime,
    until: SystemTime,
}

#[derive(Clone, Copy)]
pub(super) struct GroupBlock {
    pub(super) until: SystemTime,
    reset: Option<SystemTime>,
}

impl GroupBlock {
    fn from_window(quota: &ModelQuota, sampled: SystemTime, now: SystemTime) -> Option<Self> {
        let reset = quota.reset_time.map(SystemTime::from);
        let until = reset.or_else(|| sampled.checked_add(super::QUOTA_RETRY_FALLBACK))?;
        (sampled <= now && quota.remaining() == Some(0.0) && until > now)
            .then_some(Self { until, reset })
    }

    pub(super) fn state(self, at: SystemTime) -> QuotaState {
        QuotaState::exhausted(QuotaEvidence::UsageLimitReached, at, self.reset)
            .with_exhaustion_deadline(Some(self.until))
    }
}

impl Document {
    pub(super) fn sampled_at(&self, version: SystemTime) -> SystemTime {
        self.sampled_at.unwrap_or(version)
    }

    // 同组的窗口使用同一份成员名单，用固定窗口 ID 标识组，不依赖显示名和返回顺序
    pub(super) fn key(group: &QuotaGroup) -> Option<&str> {
        group.buckets.iter().map(|b| b.bucket_id.as_str()).min()
    }

    pub(super) fn group_for(&self, model: &str) -> Option<&QuotaGroup> {
        let mut matches = self.summary.groups.iter().filter(|g| {
            Self::key(g)
                .and_then(|k| self.bucket_models.get(k))
                .is_some_and(|ids| ids.contains(model))
        });
        let group = matches.next()?;
        matches.next().is_none().then_some(group)
    }

    /// 管理员上限只限制当前模型所在的组，不因有可用点数而解除
    pub(super) fn limit_until(
        &self,
        model: &str,
        settings: &gateway_core::account::AccountQuotaSettings,
        now: SystemTime,
    ) -> Option<SystemTime> {
        if settings.is_empty() {
            return None;
        }
        self.group_for(model)?
            .buckets
            .iter()
            .filter_map(|bucket| {
                let remaining = bucket.quota.remaining()?;
                let limit = settings.get(&bucket.bucket_id)?.limit_percent?;
                // 直接比较剩余比例，避免 1 - 0.8 落在 20% 以下
                if remaining > f64::from(100 - limit) / 100.0 {
                    return None;
                }
                // 未知重置时间时保持本地上限，给对端的短期投影到期后重读
                bucket
                    .quota
                    .reset_time
                    .map(SystemTime::from)
                    .or_else(|| now.checked_add(super::QUOTA_RETRY_FALLBACK))
                    .filter(|until| *until > now)
            })
            .max()
    }

    pub(super) fn record_rejection(
        &mut self,
        model: &str,
        at: SystemTime,
        until: SystemTime,
    ) -> bool {
        let Some(key) = self.group_for(model).and_then(Self::key) else {
            return false;
        };
        let key = key.to_owned();
        let entry = self
            .group_denials
            .entry(key)
            .or_insert(GroupDenial { at, until });
        entry.at = entry.at.max(at);
        entry.until = entry.until.max(until);
        true
    }

    pub(super) fn clear_prior_denial(&mut self, model: &str, started: SystemTime) -> bool {
        let Some(key) = self.group_for(model).and_then(Self::key) else {
            return false;
        };
        // 在途测试不能解除发送之后其他请求刚触发的拒绝
        if !self
            .group_denials
            .get(key)
            .is_some_and(|r| r.at < started && started < r.until)
        {
            return false;
        }
        let key = key.to_owned();
        self.group_denials.remove(&key);
        true
    }

    pub(super) fn denial_until(&self, group: &QuotaGroup, now: SystemTime) -> Option<SystemTime> {
        self.group_denials
            .get(Self::key(group)?)
            .filter(|r| r.at <= now && r.until > now)
            .map(|r| r.until)
    }

    pub(super) fn retain_newer_denials(&mut self, old: &Self, sampled: SystemTime) {
        for group in &self.summary.groups {
            let Some(key) = Self::key(group) else {
                continue;
            };
            if let Some(denial) = old
                .group_denials
                .get(key)
                .filter(|r| r.at > sampled && r.until > sampled)
                && self
                    .bucket_models
                    .get(key)
                    .is_some_and(|ids| Some(ids) == old.bucket_models.get(key))
            {
                self.group_denials.insert(key.to_owned(), *denial);
            }
        }
    }

    fn group_block(
        &self,
        group: &QuotaGroup,
        sampled: SystemTime,
        now: SystemTime,
        allow_credits: bool,
    ) -> Option<GroupBlock> {
        let key = Self::key(group)?;
        let denial = self
            .denial_until(group, now)
            .map(|until| GroupBlock { until, reset: None });
        if allow_credits {
            return denial;
        }
        let windows = group
            .buckets
            .iter()
            .filter_map(|b| GroupBlock::from_window(&b.quota, sampled, now));
        let members = self
            .bucket_models
            .get(key)
            .into_iter()
            .flatten()
            .filter_map(|id| {
                let block = GroupBlock::from_window(self.models.get(id)?, sampled, now)?;
                std::ptr::eq(self.group_for(id)?, group).then_some(block)
            });
        windows
            .chain(members)
            .chain(denial)
            .max_by_key(|b| (b.until, b.reset.is_some()))
    }

    pub(super) fn model_group_block(
        &self,
        model: &str,
        sampled: SystemTime,
        now: SystemTime,
        allow_credits: bool,
    ) -> Option<GroupBlock> {
        self.group_block(self.group_for(model)?, sampled, now, allow_credits)
    }

    fn first_group_to_recover(
        &self,
        sampled: SystemTime,
        now: SystemTime,
        allow_credits: bool,
    ) -> Option<GroupBlock> {
        let mut first: Option<GroupBlock> = None;
        for group in &self.summary.groups {
            let block = self.group_block(group, sampled, now, allow_credits)?;
            if first.is_none_or(|earliest| block.until < earliest.until) {
                first = Some(block);
            }
        }
        first
    }

    pub(super) fn account_state(
        &self,
        version: SystemTime,
        now: SystemTime,
        use_credits: bool,
    ) -> QuotaState {
        let sampled = self.sampled_at(version);
        if self.summary.groups.is_empty() {
            return self.access_with_credits(
                self.ungrouped_account_state(sampled),
                use_credits,
                now,
            );
        }
        // 整号在首个组恢复时放行，每个组须等所有已耗尽窗口恢复
        if let Some(block) = self.first_group_to_recover(sampled, now, false) {
            if self.can_use_credits(use_credits) {
                if let Some(denied) = self.first_group_to_recover(sampled, now, true) {
                    return denied.state(now);
                }
                return QuotaState::credits_only(now, block.reset)
                    .with_exhaustion_deadline(Some(block.until));
            }
            return block.state(now);
        }
        if self.summary.groups.iter().any(|g| {
            !g.buckets.is_empty()
                && g.buckets
                    .iter()
                    .all(|b| b.quota.remaining().is_some_and(|v| v > 0.0) && b.quota.current(now))
                && self.group_block(g, sampled, now, false).is_none()
        }) {
            QuotaState::allowed(now)
        } else {
            QuotaState::observed_unknown(now)
        }
    }
}
