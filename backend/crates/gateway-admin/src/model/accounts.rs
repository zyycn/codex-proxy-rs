//! 多 Provider 账号目录与连接测试的公共事实

use std::{
    collections::{BTreeMap, BTreeSet},
    pin::Pin,
    time::SystemTime,
};

use chrono::{DateTime, Utc};
use futures::Stream;

use gateway_core::{
    engine::probe::AccountProbeErrorSource, error::GatewayErrorKind,
    provider_ports::ProviderScopedCooldown, routing::ProviderKind, upstream::UpstreamSendState,
};

use super::{PageSize, Revision, account_groups::AccountGroupRef, observability::TimeRange};

pub use gateway_core::account::{
    AccountConcurrencyLimit, AccountErrorReason, AccountStatus, AccountStatusFacts,
    AccountStatusProjection, AccountWeight, CredentialState, QuotaAccessState, QuotaEvidence,
    QuotaState, resolve_account_status,
};

/// 账号名称共用字节和控制字符约束，清空名称由各写入操作决定
#[must_use]
pub fn valid_account_name(value: &str) -> bool {
    value.len() <= 512 && !value.chars().any(char::is_control)
}

/// 账号可用的管理操作
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProviderAccountCapabilities {
    pub credential_refresh: bool,
    pub reauthorize: bool,
    pub credential_export: bool,
    pub model_catalog_download: bool,
    pub quota_settings_supported: bool,
    pub quota_credits: bool,
    pub quota: bool,
    pub quota_refresh: bool,
    pub quota_forecast: bool,
    pub devices: bool,
    pub profile: bool,
    pub subscription: bool,
    pub avatar: bool,
    pub reset_credits: bool,
    pub consume_reset_credit: bool,
}

/// 导入时应用的账号设置；名称只覆盖单账号导入，其余设置统一应用
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountImportSettings {
    pub platform_icon: Option<String>,
    pub name: Option<String>,
    pub notes: Option<String>,
    pub enabled: bool,
    pub concurrency_limit: Option<AccountConcurrencyLimit>,
    pub rpm_limit: Option<Option<u32>>,
    pub weight: AccountWeight,
    pub model_access: Option<gateway_core::account::AccountModelAccess>,
    pub group_ids: Vec<gateway_core::routing::AccountGroupId>,
}

/// 账号列表排序字段
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountSortField {
    Name,
    Status,
    PlanType,
    Usage,
    Groups,
    LastUsedAt,
    ExpiresAt,
}

impl AccountSortField {
    /// 跨账号排序统一使用保留期内的请求，独立于每个账号的展示窗口
    #[must_use]
    pub const fn uses_retained_usage(self) -> bool {
        matches!(self, Self::Usage | Self::LastUsedAt)
    }
}

/// 账号列表排序方向
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDirection {
    Asc,
    Desc,
}

/// 一组完整的账号排序规则
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountSort {
    pub field: AccountSortField,
    pub direction: SortDirection,
}

/// 账号列表的存储查询条件
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountListQuery {
    pub page: u32,
    pub page_size: PageSize,
    pub provider_kind: Option<ProviderKind>,
    pub group_filter: Option<AccountGroupFilter>,
    pub search: Option<String>,
    pub status: Option<AccountStatus>,
    /// 按优先级排列，空列表使用默认顺序
    pub sort: Vec<AccountSort>,
}

/// Admin query service 从运行态存储取得的当前账号冷却快照
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountRuntimeSnapshot {
    /// 模型维度冷却独立于整账号冷却，不能据此阻断其他模型
    pub model_cooldowns: BTreeMap<String, Vec<ProviderScopedCooldown>>,
    pub protection_rules: BTreeMap<String, Vec<gateway_core::account::AccountProtectionMatch>>,
    pub cooldown: BTreeMap<String, gateway_core::account::AccountCooldown>,
    /// `None` 表示实时 lease 存储不可用；`Some` 中未出现的账号当前使用量为零
    pub in_flight: Option<BTreeMap<String, u64>>,
}

/// 展示状态计入模型和模型组限流，整号可用性独立用于统计容量
pub struct AccountDisplayStatus {
    pub projection: AccountStatusProjection,
    pub model_cooldowns: Vec<ProviderScopedCooldown>,
    pub(super) available: bool,
}

impl AccountRuntimeSnapshot {
    /// 分页筛选与逐账号投影使用同一时刻，凭据版本由各自的账号快照核对
    pub fn active_model_revisions(&self, now: SystemTime) -> impl Iterator<Item = (&str, u64)> {
        self.model_cooldowns.iter().flat_map(move |(id, models)| {
            active_model_cooldowns(models, now)
                .map(|model| (id.as_str(), model.credential_revision().get()))
        })
    }

    #[must_use]
    pub(super) fn display_status(
        &self,
        account_id: &str,
        revision: Revision,
        mut facts: AccountStatusFacts,
        now: SystemTime,
    ) -> AccountDisplayStatus {
        facts.cooldown = self.cooldown.get(account_id).copied();
        let mut projection = resolve_account_status(&facts, now);
        let available = projection.status == AccountStatus::Normal;
        let models = self
            .model_cooldowns
            .get(account_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let model_cooldowns = active_model_cooldowns(models, now)
            .filter(|model| model.credential_revision().get() == revision.get())
            .cloned()
            .collect::<Vec<_>>();
        let group_limited = facts
            .quota
            .group_limited_until()
            .is_some_and(|until| until > now);
        if (group_limited || !model_cooldowns.is_empty())
            && matches!(
                projection.status,
                AccountStatus::Normal | AccountStatus::QuotaPaused
            )
        {
            projection.status = AccountStatus::RateLimited;
        }
        AccountDisplayStatus {
            projection,
            model_cooldowns,
            available,
        }
    }
}

fn active_model_cooldowns(
    models: &[ProviderScopedCooldown],
    now: SystemTime,
) -> impl Iterator<Item = &ProviderScopedCooldown> {
    models.iter().filter(move |model| model.until() > now)
}

/// 恢复任务读取的冻结快照；generation 将异步结果绑定到本次冻结
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountFreeze {
    pub credential_revision: Revision,
    pub until: DateTime<Utc>,
    pub generation: String,
    pub requires_probe: bool,
    pub duration_seconds: Option<u64>,
    pub probe_model: Option<String>,
    pub protection_rules: Vec<gateway_core::account::AccountProtectionMatch>,
}

/// 可选的账号分组成员筛选条件
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountGroupFilter {
    Group(gateway_core::routing::AccountGroupId),
    Ungrouped,
}

/// 账号公共存储投影；Provider 专属字段不进入此结构
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRecord {
    pub quota_paused: bool,
    pub quota_settings: gateway_core::account::AccountQuotaSettings,
    pub auto_use_quota_credits: bool,
    pub id: String,
    pub provider_kind: ProviderKind,
    pub groups: Vec<AccountGroupRef>,
    pub name: String,
    pub notes: Option<String>,
    pub email: Option<String>,
    pub upstream_user_id: Option<String>,
    pub upstream_account_id: Option<String>,
    pub plan_type: Option<String>,
    pub authentication_kind: String,
    pub credential_revision: Revision,
    pub has_refresh_token: bool,
    pub access_token_expires_at: Option<DateTime<Utc>>,
    pub next_refresh_at: Option<DateTime<Utc>>,
    pub enabled: bool,
    pub concurrency_limit: Option<AccountConcurrencyLimit>,
    pub rpm_limit: Option<u32>,
    pub weight: AccountWeight,
    pub model_access: gateway_core::account::AccountModelAccess,
    pub outbound_proxy_id: Option<String>,
    pub outbound_proxy: Option<gateway_core::account::OutboundProxy>,
    pub outbound_proxy_enabled: bool,
    pub outbound_proxy_blocked: bool,
    pub credential_state: CredentialState,
    pub credential_observed_at: DateTime<Utc>,
    pub quota: QuotaState,
    pub last_error_reason: Option<AccountErrorReason>,
    pub last_error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl AccountRecord {
    /// 账号启停设置单独保留，代理限制只影响当前可用性
    #[must_use]
    pub fn effectively_enabled(&self) -> bool {
        self.enabled && !self.outbound_proxy_blocked
    }

    pub(crate) fn require_outbound_access(&self) -> Result<(), super::AdminError> {
        if self.outbound_proxy_blocked {
            return Err(super::AdminError::conflict(
                "绑定的代理已禁用，请先启用代理或修改账号绑定",
            ));
        }
        Ok(())
    }

    #[must_use]
    pub fn display_status(
        &self,
        runtime: &AccountRuntimeSnapshot,
        now: SystemTime,
    ) -> AccountDisplayStatus {
        runtime.display_status(
            &self.id,
            self.credential_revision,
            AccountStatusFacts {
                quota_paused: self.quota_paused,
                enabled: self.effectively_enabled(),
                credential_state: self.credential_state,
                access_token_expires_at: self.access_token_expires_at.map(Into::into),
                quota: self.quota,
                cooldown: None,
                last_error_reason: self.last_error_reason,
                last_error_message: self.last_error_message.clone(),
            },
            now,
        )
    }

    /// 返回生效中的显式代理，调用方须先检查出站限制
    #[must_use]
    pub fn effective_outbound_proxy(&self) -> Option<&gateway_core::account::OutboundProxy> {
        self.outbound_proxy
            .as_ref()
            .filter(|_| self.outbound_proxy_enabled)
    }
}

pub use super::observability::{
    AccountModelUsage, AccountPoolMetrics as AccountSummary, AccountRequestBucket,
    CurrencyCost as AccountCost,
};

/// 账号历史用量聚合
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountUsage {
    pub account_id: String,
    pub request_count: u64,
    pub success_count: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub cache_write_input_tokens: Option<u64>,
    pub reasoning_output_tokens: Option<u64>,
    pub image_input_tokens: Option<u64>,
    pub image_output_tokens: Option<u64>,
    pub image_request_count: u64,
    pub image_request_failed_count: u64,
    pub total_tokens: Option<u64>,
    pub cost_coverage: super::observability::CostCoverage,
    pub costs: Vec<AccountCost>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub request_buckets: Vec<AccountRequestBucket>,
    pub models: Vec<AccountModelUsage>,
}

/// 某个账号在调用方指定时间窗口内的本地用量查询
///
/// `key` 只用于把聚合结果关联回调用方的窗口，不承载 Provider 私有语义
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountUsageWindowQuery {
    /// 指定时只汇总这些上游模型的请求
    pub models: Option<BTreeSet<String>>,
    pub account_id: String,
    pub key: String,
    pub range: TimeRange,
}

/// 一个账号时间窗口用量查询的结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountUsageWindowResult {
    pub account_id: String,
    pub key: String,
    pub usage: AccountUsage,
}

/// 账号列表页所需的完整存储事实
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountPage {
    pub config_revision: Revision,
    pub items: Vec<AccountPageItem>,
    pub total: u64,
    pub summary: AccountSummary,
}

/// 同一状态快照下的账号事实与唯一状态投影
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountPageItem {
    pub model_cooldowns: Vec<ProviderScopedCooldown>,
    pub platform_icon: Option<String>,
    pub outbound_proxy_summary: Option<super::proxies::AccountProxySummary>,
    pub protection_rules: Vec<gateway_core::account::AccountProtectionMatch>,
    pub account: AccountRecord,
    pub projection: AccountStatusProjection,
    pub capacity: AccountCapacity,
}

/// 网关配置的账号并发上限与查询时的占用，不包含排队请求或上游隐藏限制
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountCapacity {
    /// 实时租约读取失败时为 `None`，不能当作空闲
    pub used_slots: Option<u64>,
    /// 应用账号覆盖或继承默认值后的普通并发上限；`None` 表示不限
    pub total_slots: Option<u64>,
}

/// 账号可编辑事实的一次性替换命令
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateAccount {
    pub platform_icon: Option<String>,
    pub account_id: String,
    /// 缺省保留名称，空字符串清除名称并使用邮箱展示
    pub name: Option<String>,
    /// 缺省保留备注；空字符串清空备注
    pub notes: Option<String>,
    pub enabled: bool,
    pub concurrency_limit: Option<AccountConcurrencyLimit>,
    pub rpm_limit: Option<Option<u32>>,
    pub weight: AccountWeight,
    pub model_access: Option<gateway_core::account::AccountModelAccess>,
    pub group_ids: Vec<gateway_core::routing::AccountGroupId>,
    pub outbound_proxy: Option<super::proxies::AccountProxySelection>,
}

/// 账号更新结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountUpdateResult {
    pub config_revision: Revision,
    pub account_id: gateway_core::account::ProviderAccountId,
}

/// 仅修改显式字段的批量账号设置命令
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchUpdateAccounts {
    pub quota_settings: Option<gateway_core::account::AccountQuotaSettings>,
    pub auto_use_quota_credits: Option<bool>,
    pub account_ids: Vec<String>,
    pub enabled: Option<bool>,
    pub concurrency_limit: Option<Option<AccountConcurrencyLimit>>,
    pub rpm_limit: Option<Option<u32>>,
    pub weight: Option<AccountWeight>,
    pub model_access: Option<gateway_core::account::AccountModelAccess>,
    pub group_ids: Option<Vec<gateway_core::routing::AccountGroupId>>,
    pub outbound_proxy: Option<super::proxies::AccountProxySelection>,
}

/// 已按拟提交策略重算的账号暂停结果，以快照版本防止旧判断覆盖新观测
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedQuotaPause {
    pub settings: gateway_core::account::AccountQuotaSettings,
    pub previous_settings: gateway_core::account::AccountQuotaSettings,
    pub observed_at: Option<DateTime<Utc>>,
    pub access_observed_at: Option<DateTime<Utc>>,
    pub revision: Revision,
    pub paused: bool,
}

pub type PreparedQuotaPauses = std::collections::BTreeMap<String, PreparedQuotaPause>;

/// 批量账号更新结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountsUpdateResult {
    pub config_revision: Revision,
    pub account_ids: Vec<gateway_core::account::ProviderAccountId>,
}

/// 账号批量删除命令
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteAccounts {
    pub account_ids: Vec<String>,
}

/// 账号连接测试的语义事件
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountConnectionTestEvent {
    Started {
        model: String,
    },
    Request {
        model: String,
        input_text: String,
        stream: bool,
        store: bool,
    },
    Content {
        text: String,
    },
    Completed,
    Failed {
        source: AccountProbeErrorSource,
        gateway_error_code: GatewayErrorKind,
        proxy_hint: Option<gateway_core::error::ProxyConnectionHint>,
        send_state: Option<UpstreamSendState>,
        message: String,
        provider_error_code: Option<String>,
        provider_error_type: Option<String>,
        upstream_status: Option<u16>,
        upstream_content_type: Option<String>,
        upstream_body: Option<String>,
    },
}

/// 每次连接测试独占的有限事件流
pub type AccountConnectionTestEventStream =
    Pin<Box<dyn Stream<Item = AccountConnectionTestEvent> + Send + 'static>>;

/// 单个账号普通并发池的实时租约明细，不关联请求历史
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountConcurrencyEntry {
    pub lease_id: String,
    pub request_id: Option<String>,
    pub client_key_id: Option<String>,
    pub client_key_name: Option<String>,
    pub model: Option<String>,
    pub client_ip: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub acquired_at: Option<DateTime<Utc>>,
}

/// 同一次 Redis 读取中的当前占用数和分页明细
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountConcurrencyPage {
    pub entries: Vec<AccountConcurrencyEntry>,
    pub total: u64,
    pub observed_at: DateTime<Utc>,
}
