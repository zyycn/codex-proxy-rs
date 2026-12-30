//! 账号、队列与分组资源合同，实例自有资源用稳定的 resource_key 标识

use serde::{Deserialize, Serialize};

pub const ACCOUNT_SCHEDULING_UPDATE: &str = "host.accounts.update_scheduling";
pub const ACCOUNT_QUEUES: &str = "host.data.accounts.queues";
pub const KEY_QUEUES: &str = "host.data.keys.queues";
pub const GROUPS_LIST: &str = "host.data.groups.list";

/// 账号的持久化调度设置，独立于额度、健康状态和在途数
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountScheduling {
    pub name: String,
    pub enabled: bool,
    /// 0 表示继承，正数表示账号独立上限
    pub concurrency_limit: u32,
    pub weight: u16,
    pub group_ids: Vec<String>,
}

/// 按账号比较并替换完整调度设置，分组按集合比较
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountSchedulingUpdate {
    pub account_id: String,
    pub expected: AccountScheduling,
    pub replacement: AccountScheduling,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSchedulingUpdated {
    pub changed: bool,
}

/// 数值缺失表示本次无法观测，等待数包含仍持有队位的队首
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueCounts {
    pub in_flight: Option<u64>,
    pub waiting: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountQueue {
    pub account_id: String,
    pub provider_id: String,
    pub scheduling: AccountScheduling,
    /// 整号可用性，不包括请求级模型、权限或剩余名额判断
    pub available: Option<bool>,
    /// 普通池生效上限，0 表示无限制
    pub maximum_concurrency: u32,
    pub ordinary: QueueCounts,
    pub reserved: QueueCounts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountQueuePage {
    pub accounts: Vec<AccountQueue>,
    pub next_cursor: Option<String>,
    pub max_waiting: u32,
    /// Guardian 预留池配置，0 表示未预留
    pub guardian_reserved_concurrency: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyQueueQuery {
    pub client_key_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyQueue {
    pub client_key_id: String,
    pub counts: QueueCounts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyQueues {
    pub max_waiting: u32,
    pub keys: Vec<KeyQueue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupListQuery {
    pub page: u32,
    pub page_size: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupCapacity {
    /// 缺失表示租约存储不可用
    pub used_slots: Option<u64>,
    /// 缺失表示可用账号中存在并发不限的账号
    pub total_slots: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub capacity: GroupCapacity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupPage {
    pub items: Vec<Group>,
    pub total: u64,
}

pub const GROUP_ENSURE: &str = "host.groups.ensure";
pub const GROUP_MEMBERS: &str = "host.groups.change_members";
pub const KEY_ENSURE: &str = "host.keys.ensure";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupEnsureRequest {
    pub resource_key: String,
    pub name: String,
    pub color: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupMembersChange {
    pub resource_key: String,
    #[serde(default)]
    pub add: Vec<String>,
    #[serde(default)]
    pub remove: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyEnsureRequest {
    pub resource_key: String,
    pub name: String,
    /// 必须包含至少一个本实例分组，不能创建不受分组约束的 Key
    pub group_resource_keys: Vec<String>,
    #[serde(default)]
    pub max_concurrency: u64,
    #[serde(default)]
    pub requests_per_minute: u64,
    pub daily_limit_usd: String,
    pub weekly_limit_usd: String,
}

/// 返回非秘密身份；调用模型时使用 id，密钥明文仍由管理员管理
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedResource {
    pub id: String,
    pub name: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupMembersChanged {
    pub added: u64,
    pub removed: u64,
}
