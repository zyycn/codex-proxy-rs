//! 自动重置卡的持久计划与查询投影，不保存上游凭据或完整卡片

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedResetCredit {
    pub id: String,
    pub expires_at: DateTime<Utc>,
}

impl PlannedResetCredit {
    /// 提前窗口的前 10% 用于错峰，最多一分钟，其余时间留给失败恢复
    #[must_use]
    pub fn consume_at(&self, account_id: &str, lead_minutes: u32) -> DateTime<Utc> {
        let lead_seconds = i64::from(lead_minutes) * 60;
        let mut hash = Sha256::new();
        hash.update(account_id.as_bytes());
        hash.update([0]);
        hash.update(self.id.as_bytes());
        let digest = hash.finalize();
        let offset = i64::from(u16::from_be_bytes([digest[0], digest[1]]))
            % (lead_seconds / 10).clamp(1, 60);
        self.expires_at - chrono::Duration::seconds(lead_seconds - offset)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingResetCredit {
    pub credit: PlannedResetCredit,
    pub redeem_request_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetCreditAutomationState {
    pub next_discovery_at: DateTime<Utc>,
    pub credits: Vec<PlannedResetCredit>,
    pub next_weekly_check_at: Option<DateTime<Utc>>,
    /// 同一次低额度只消费一次，等待消费后的恢复观测再允许提前用卡
    pub awaiting_weekly_recovery_since: Option<DateTime<Utc>>,
    pub pending: Option<PendingResetCredit>,
    pub retry_at: Option<DateTime<Utc>>,
    pub failures: u32,
    pub last_result: Option<String>,
}

impl ResetCreditAutomationState {
    /// 只返回尚未触发的临期计划，未确认结果和重试不作为预计重置
    #[must_use]
    pub fn upcoming_consumption(
        &self,
        account_id: &str,
        lead_minutes: u32,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        if self.pending.is_some() || self.retry_at.is_some() {
            return None;
        }
        self.next_consumption(account_id, lead_minutes)
            .filter(|due| *due > now)
    }

    #[must_use]
    pub fn next_consumption(&self, account_id: &str, lead_minutes: u32) -> Option<DateTime<Utc>> {
        self.credits
            .iter()
            .map(|credit| credit.consume_at(account_id, lead_minutes))
            .min()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetCreditAutomation {
    pub account_id: String,
    pub enabled: bool,
    /// 零表示尚未创建；每次持久状态写入都递增版本
    pub revision: u64,
    pub next_run_at: DateTime<Utc>,
    pub state: ResetCreditAutomationState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResetCreditAutomationStatus {
    pub enabled: bool,
    pub lead_minutes: u32,
    #[serde(default)]
    pub also_on_expiry: bool,
    pub weekly_trigger_remaining_percent: Option<u32>,
    pub next_discovery_at: Option<DateTime<Utc>>,
    pub next_consume_at: Option<DateTime<Utc>>,
    pub last_result: Option<String>,
}
