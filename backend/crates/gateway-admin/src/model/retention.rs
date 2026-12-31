//! 历史数据保留窗口与按记录到期的清理目标

use chrono::{DateTime, Days, Utc};

use super::AdminError;

/// 按 UTC 整天回溯，未启用按天清理或窗口覆盖全部可表示时间时没有截止点
#[must_use]
pub fn retention_cutoff(now: DateTime<Utc>, days: u32) -> Option<DateTime<Utc>> {
    if days == 0 {
        return None;
    }
    now.checked_sub_days(Days::new(u64::from(days)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionTarget {
    ModelRequests,
    OpsEvents,
    AdminAuditEvents,
    PluginEndpointAccounts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    usage_days: u32,
    ops_days: u32,
    audit_days: u32,
}

impl RetentionPolicy {
    /// 保留期管理与全量设置保存共用的字段约束
    pub fn validate_values(
        usage_days: u32,
        ops_days: u32,
        audit_days: u32,
    ) -> Result<(), &'static str> {
        for (valid, field) in [
            (usage_days > 0, "usage_retention_days"),
            (ops_days > 0, "ops_event_retention_days"),
            (audit_days > 0, "audit_retention_days"),
        ] {
            if !valid {
                return Err(field);
            }
        }
        Ok(())
    }

    pub fn try_new(usage_days: u32, ops_days: u32, audit_days: u32) -> Result<Self, AdminError> {
        if Self::validate_values(usage_days, ops_days, audit_days).is_err() {
            return Err(AdminError::invalid(
                "请求、事件与审计保留期必须为正整数天数",
            ));
        }
        Ok(Self {
            usage_days,
            ops_days,
            audit_days,
        })
    }

    /// 端点绑定由插件逐条指定有效期，不使用历史保留窗口
    #[must_use]
    pub const fn days(self, target: RetentionTarget) -> Option<u32> {
        match target {
            RetentionTarget::ModelRequests => Some(self.usage_days),
            RetentionTarget::OpsEvents => Some(self.ops_days),
            RetentionTarget::AdminAuditEvents => Some(self.audit_days),
            RetentionTarget::PluginEndpointAccounts => None,
        }
    }
}
