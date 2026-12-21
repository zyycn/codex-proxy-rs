//! Antigravity 账号额度文档、刷新与调度投影入口

mod document;
mod groups;
mod service;

pub(crate) use service::{CandidateQuota, QuotaService, QuotaTask};

// agy 1.6.1 按这两个 ID 识别 Gemini Team，其他 Workspace 套餐不能据此推断
pub(crate) fn team_plan_display(id: &str) -> Option<&'static str> {
    match id.trim() {
        "ws-gemini-teams-standard-tier" => Some("Team Standard"),
        "ws-gemini-teams-premium-tier" => Some("Team Premium"),
        _ => None,
    }
}

/// 上游确认耗尽但未提供重置时刻时，本地最多等待五分钟再放行尝试
pub(crate) const QUOTA_RETRY_FALLBACK: std::time::Duration = std::time::Duration::from_secs(300);
