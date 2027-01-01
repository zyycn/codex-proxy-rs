//! 管理端实时队列查询与观测快照，保留请求顺序及未知计数

use serde::{Deserialize, Serialize};

/// 账号与 Key 合计 1 至 200 个 ID
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueueQuery {
    #[serde(default)]
    pub account_ids: Vec<String>,
    #[serde(default)]
    pub client_key_ids: Vec<String>,
}

/// 每个计数独立读取，None 表示不可读
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueCounts {
    #[serde(deserialize_with = "Option::deserialize")]
    pub waiting: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub in_flight: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountQueues {
    pub account_id: String,
    pub ordinary: QueueCounts,
    pub reserved: QueueCounts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientKeyQueue {
    pub client_key_id: String,
    #[serde(flatten)]
    pub counts: QueueCounts,
}

/// 实时快照不预留队位或租约
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueSnapshot {
    pub accounts: Vec<AccountQueues>,
    pub client_keys: Vec<ClientKeyQueue>,
}
