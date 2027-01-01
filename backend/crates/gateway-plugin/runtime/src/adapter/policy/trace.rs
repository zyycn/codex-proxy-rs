//! 从已转换的策略决定提取固定类别与规则数量，不保留模型、候选或插件自由文本

use gateway_core::engine::policy::{
    AccountScheduleDecision, AccountScheduleRule, ModelRouteDecision, RetryDecision,
};
use serde_json::{Value, json};

pub(super) trait DecisionSummary {
    fn summary(&self) -> Value;
}

impl DecisionSummary for ModelRouteDecision {
    fn summary(&self) -> Value {
        let decision = match self {
            Self::Unhandled => "unhandled",
            Self::Route { .. } => "route",
            Self::Reject => "reject",
        };
        json!({"decision": decision})
    }
}

impl DecisionSummary for AccountScheduleDecision {
    fn summary(&self) -> Value {
        match self {
            Self::Reject => json!({"decision": "reject"}),
            Self::Pick(_) => json!({"decision": "pick"}),
            Self::Delegate { rules } => {
                let (mut excluded, mut delayed, mut scored) = (0_u64, 0_u64, 0_u64);
                for rule in rules {
                    match rule {
                        AccountScheduleRule::Exclude { .. } => excluded += 1,
                        AccountScheduleRule::Delay { .. } => delayed += 1,
                        AccountScheduleRule::Score { .. } => scored += 1,
                    }
                }
                json!({"decision": "delegate", "excluded": excluded, "delayed": delayed, "scored": scored})
            }
        }
    }
}

impl DecisionSummary for RetryDecision {
    fn summary(&self) -> Value {
        let decision = match self {
            Self::Delegate => "delegate",
            Self::Stop => "stop",
            Self::Retry => "retry",
        };
        json!({"decision": decision})
    }
}
