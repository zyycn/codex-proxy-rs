//! Antigravity 账号额度文档、刷新与调度投影入口

mod document;
mod groups;
mod service;
mod warmup;

pub(crate) use service::{CandidateQuota, QuotaService, QuotaTask};

/// 上游确认耗尽但未提供重置时刻时，本地最多等待五分钟再放行尝试
pub(crate) const QUOTA_RETRY_FALLBACK: std::time::Duration = std::time::Duration::from_secs(300);

// 资源查询的本地退避；上游要求更久时以服务端提示为准
pub(crate) const QUERY_RETRY_INITIAL: std::time::Duration = std::time::Duration::from_secs(30);
pub(crate) const QUERY_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(300);
