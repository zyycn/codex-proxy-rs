//! 管理员按额度窗口设置的使用上限与到期预热策略

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(try_from = "BTreeMap<String, QuotaBucketSettings>")]
pub struct AccountQuotaSettings(BTreeMap<String, QuotaBucketSettings>);

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuotaBucketSettings {
    #[cfg_attr(feature = "openapi", schema(minimum = 1, maximum = 100))]
    pub limit_percent: Option<u8>,
    pub warmup: Option<QuotaBucketWarmup>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaBucketWarmup {
    pub model: String,
}

impl QuotaBucketWarmup {
    /// 留出正常请求先启动窗口的时间，复查失败后也按此间隔重试
    pub const RESET_DELAY: chrono::TimeDelta = chrono::TimeDelta::minutes(5);
    /// 长周期桶提前重置的复查间隔，独立于常规额度恢复
    pub const PROBE_INTERVAL: chrono::TimeDelta = chrono::TimeDelta::hours(1);

    /// 批量启用或停机恢复时将额外复查摊到 30 轮，正常到期预热不占名额
    #[must_use]
    pub const fn probe_budget(accounts: usize) -> usize {
        accounts.div_ceil(30)
    }
}

impl AccountQuotaSettings {
    #[must_use]
    pub const fn disabled() -> Self {
        Self(BTreeMap::new())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&QuotaBucketSettings> {
        self.0.get(key)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &QuotaBucketSettings)> {
        self.0
            .iter()
            .map(|(key, settings)| (key.as_str(), settings))
    }

    #[must_use]
    pub fn has_warmup(&self) -> bool {
        self.0.values().any(|settings| settings.warmup.is_some())
    }

    #[must_use]
    pub fn contains(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    #[must_use]
    pub fn reached(&self, key: &str, used: Option<f64>) -> bool {
        self.0
            .get(key)
            .and_then(|settings| settings.limit_percent)
            .zip(used)
            .is_some_and(|(limit, used)| used >= f64::from(limit))
    }
}

impl TryFrom<BTreeMap<String, QuotaBucketSettings>> for AccountQuotaSettings {
    type Error = &'static str;

    fn try_from(limits: BTreeMap<String, QuotaBucketSettings>) -> Result<Self, Self::Error> {
        if limits.iter().any(|(key, settings)| {
            key.is_empty()
                || key.len() > 256
                || key.chars().any(char::is_control)
                || settings
                    .limit_percent
                    .is_some_and(|limit| !(1..=100).contains(&limit))
                || settings.warmup.as_ref().is_some_and(|warmup| {
                    warmup.model.is_empty()
                        || warmup.model.len() > 128
                        || warmup.model.trim() != warmup.model
                        || warmup.model.chars().any(char::is_control)
                })
        }) {
            return Err("额度桶设置无效");
        }
        Ok(Self(limits))
    }
}

/// 合并时读到的快照版本，时间为空表示当时尚无快照
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaMergeBase {
    pub observed_at: Option<std::time::SystemTime>,
}

/// 此次判断依据的策略，以及是否有通用窗口触发暂停
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaPauseDecision {
    pub limits: AccountQuotaSettings,
    /// 与快照时间共同校验合并基线，防止同一快照时间内的访问更新被覆盖
    pub expected_access_observed_at: Option<std::time::SystemTime>,
    pub paused: bool,
}
