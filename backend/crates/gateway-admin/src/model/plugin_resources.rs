//! 插件资源归属由宿主调用上下文给出，不能由插件参数选择实例或代次

use super::Revision;

#[derive(Debug, Clone)]
pub struct PluginResourceOwner {
    pub instance_id: String,
    pub artifact_sha256: String,
    pub revision: Revision,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedResource {
    pub id: String,
    pub name: String,
    pub enabled: bool,
}

pub struct ResourceMutation<T> {
    /// 没有事实变化时不递增配置 revision，也不触发发布
    pub revision: Option<Revision>,
    pub value: T,
}

pub struct GroupMembersChange {
    pub resource_key: String,
    pub add: Vec<String>,
    pub remove: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupMembersChanged {
    pub added: u64,
    pub removed: u64,
}

/// 插件 Key 的首次创建设置；分组始终从本实例资源键解析
pub struct ManagedKeyConfig {
    pub name: String,
    pub limits: gateway_core::policy::RateLimits,
    pub budget: gateway_core::engine::budget::ClientBudgetLimits,
}

/// 排队与执行是独立的观测，缺失时不能推断为空闲
#[derive(Debug, Default, Clone, Copy)]
pub struct QueueCounts {
    pub in_flight: Option<usize>,
    pub waiting: Option<usize>,
}

pub struct AccountQueue {
    pub account: super::accounts::AccountRecord,
    pub maximum_concurrency: u32,
    pub available: Option<bool>,
    pub ordinary: QueueCounts,
    pub reserved: QueueCounts,
}

pub struct AccountQueuePage {
    pub accounts: Vec<AccountQueue>,
    pub next_cursor: Option<gateway_core::account::ProviderAccountId>,
    pub max_waiting: u32,
    pub guardian_reserved_concurrency: u32,
}

pub struct KeyQueues {
    pub max_waiting: u32,
    pub counts: Vec<QueueCounts>,
}

/// 仅允许替换这些设置，凭据、额度和健康状态不参与比较
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountScheduling {
    pub name: String,
    pub enabled: bool,
    pub concurrency_limit: Option<gateway_core::account::AccountConcurrencyLimit>,
    pub weight: gateway_core::account::AccountWeight,
    pub group_ids: Vec<gateway_core::routing::AccountGroupId>,
}

#[derive(Clone, Debug)]
pub struct AccountSchedulingUpdate {
    pub account_id: gateway_core::account::ProviderAccountId,
    pub expected: AccountScheduling,
    pub replacement: AccountScheduling,
}
