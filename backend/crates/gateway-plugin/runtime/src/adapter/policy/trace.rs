//! 从已转换的策略决定提取固定类别与规则数量，不保留模型、候选或插件自由文本

use gateway_core::engine::policy::{
    AccountScheduleDecision, AccountScheduleRule, ModelRouteDecision, RetryDecision,
};
use serde::Serialize;

#[derive(Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub(super) enum Decision {
    Unhandled,
    Route,
    Reject,
    Pick,
    Delegate,
    #[serde(rename = "delegate")]
    Schedule {
        excluded: u64,
        delayed: u64,
        scored: u64,
    },
    Stop,
    Retry,
    Invalid,
}

pub(super) trait DecisionSummary {
    fn summary(&self) -> Decision;
}

impl DecisionSummary for ModelRouteDecision {
    fn summary(&self) -> Decision {
        match self {
            Self::Unhandled => Decision::Unhandled,
            Self::Route { .. } => Decision::Route,
            Self::Reject => Decision::Reject,
        }
    }
}

impl DecisionSummary for AccountScheduleDecision {
    fn summary(&self) -> Decision {
        match self {
            Self::Reject => Decision::Reject,
            Self::Pick(_) => Decision::Pick,
            Self::Delegate { rules } => {
                let (mut excluded, mut delayed, mut scored) = (0_u64, 0_u64, 0_u64);
                for rule in rules {
                    match rule {
                        AccountScheduleRule::Exclude { .. } => excluded += 1,
                        AccountScheduleRule::Delay { .. } => delayed += 1,
                        AccountScheduleRule::Score { .. } => scored += 1,
                    }
                }
                Decision::Schedule {
                    excluded,
                    delayed,
                    scored,
                }
            }
        }
    }
}

impl DecisionSummary for RetryDecision {
    fn summary(&self) -> Decision {
        match self {
            Self::Delegate => Decision::Delegate,
            Self::Stop => Decision::Stop,
            Self::Retry => Decision::Retry,
        }
    }
}
