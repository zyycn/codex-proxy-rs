//! 账号导入任务的进程内输入、执行归属与可公开结果

use chrono::{DateTime, Utc};
use gateway_core::{account::ProviderAccountId, routing::ProviderKind};
use uuid::Uuid;

use super::{
    AdminError, MutationContext,
    problem::{AccountError, Problem},
    provider_credentials::ImportCredentials,
};

pub const MAX_IMPORT_TASK_ITEMS: usize = 200;

/// 请求解析和直接服务调用共用准入约束，先检查数量再处理凭据
pub fn validate_import_count(count: usize) -> Result<(), AdminError> {
    if count == 0 {
        return Err(AccountError::ImportEmpty.into());
    }
    if count > MAX_IMPORT_TASK_ITEMS {
        return Err(AccountError::ImportLimitExceeded {
            limit: MAX_IMPORT_TASK_ITEMS,
        }
        .into());
    }
    Ok(())
}

#[derive(Debug)]
pub struct ImportTaskInput {
    pub provider: ProviderKind,
    pub command: ImportCredentials,
}

#[derive(Debug)]
pub struct SubmitImportTask {
    pub submission_id: Uuid,
    /// API 对完整输入计算摘要；用于区分丢失响应后的重试与修改后的新提交
    pub fingerprint: [u8; 32],
    pub context: MutationContext,
    pub items: Vec<ImportTaskInput>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportItemStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Unknown,
    Skipped,
}

impl ImportItemStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportTaskClaim {
    pub task_id: Uuid,
    pub index: usize,
    pub owner: String,
    pub generation: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ImportTaskItem {
    pub index: usize,
    pub provider: ProviderKind,
    pub status: ImportItemStatus,
    #[serde(serialize_with = "serialize_ids", deserialize_with = "deserialize_ids")]
    pub account_ids: Vec<ProviderAccountId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<Problem>,
}

#[derive(Debug, Clone, Default)]
pub struct ImportTaskCounts {
    pub pending: usize,
    pub running: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub unknown: usize,
    pub skipped: usize,
    pub imported_accounts: usize,
}

#[derive(Debug, Clone)]
pub struct ImportTaskSummary {
    pub task_id: Uuid,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub stop_requested: bool,
    pub total: usize,
    pub counts: ImportTaskCounts,
}

#[derive(Debug, Clone)]
pub struct ImportTaskDetail {
    pub summary: ImportTaskSummary,
    pub items: Vec<ImportTaskItem>,
}

fn serialize_ids<S: serde::Serializer>(
    ids: &[ProviderAccountId],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(ids.iter().map(ProviderAccountId::as_str))
}

fn deserialize_ids<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<ProviderAccountId>, D::Error> {
    use serde::Deserialize as _;
    Vec::<String>::deserialize(deserializer)?
        .into_iter()
        .map(|id| ProviderAccountId::new(id).map_err(serde::de::Error::custom))
        .collect()
}
