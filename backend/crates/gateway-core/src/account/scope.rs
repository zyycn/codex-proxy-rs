//! 请求认证时冻结的账号范围与目录，不依赖路由选择器

use super::{AccountModelAccess, FastMode, GroupFeature, GroupPermissions, ProviderAccountId};
use crate::identity::ProviderKind;
use crate::validation::{IdentifierError, RoutingError};
use indexmap::IndexMap;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt,
    sync::Arc,
};

/// `account_groups.id` 的核心值对象
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AccountGroupId(String);

impl AccountGroupId {
    /// 校验并创建账号分组 ID
    pub fn new(value: impl Into<String>) -> Result<Self, IdentifierError> {
        let value = value.into();
        let Some(suffix) = value.strip_prefix("grp_") else {
            return Err(IdentifierError::MissingPrefix { expected: "grp_" });
        };
        if suffix.len() != 32
            || !suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(IdentifierError::InvalidFormat);
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AccountGroupId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// 快照中一个账号的 Provider 与分组归属
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeAccount {
    provider_kind: ProviderKind,
    group_ids: Arc<BTreeSet<AccountGroupId>>,
    model_access: super::AccountModelAccess,
    direct_authentication_kind: Option<String>,
}

impl RuntimeAccount {
    #[must_use]
    pub fn new(provider_kind: ProviderKind, group_ids: BTreeSet<AccountGroupId>) -> Self {
        Self {
            provider_kind,
            group_ids: Arc::new(group_ids),
            model_access: super::AccountModelAccess::all(),
            direct_authentication_kind: None,
        }
    }

    #[must_use]
    pub fn with_model_access(mut self, model_access: super::AccountModelAccess) -> Self {
        self.model_access = model_access;
        self
    }

    /// Provider 确认该认证方式直接使用自身资源，而非继续转供另一个节点
    #[must_use]
    pub fn with_direct_authentication_kind(mut self, kind: Option<String>) -> Self {
        self.direct_authentication_kind = kind;
        self
    }

    #[must_use]
    pub const fn is_direct_account(&self) -> bool {
        self.direct_authentication_kind.is_some()
    }

    #[must_use]
    pub fn direct_authentication_kind(&self) -> Option<&str> {
        self.direct_authentication_kind.as_deref()
    }

    #[must_use]
    pub const fn model_access(&self) -> &super::AccountModelAccess {
        &self.model_access
    }

    #[must_use]
    pub const fn provider_kind(&self) -> &ProviderKind {
        &self.provider_kind
    }

    #[must_use]
    pub fn group_ids(&self) -> &BTreeSet<AccountGroupId> {
        &self.group_ids
    }
}

/// 全快照共享的账号、Provider 与分组反向索引
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeAccountDirectory {
    pub schedules: super::duty::AccountSchedules,
    // 从有序输入一次性构造，冻结后保留原遍历顺序并支持按 ID 常数期望时间查找
    pub(crate) blocked_accounts: Arc<HashSet<ProviderAccountId>>,
    accounts: IndexMap<ProviderAccountId, RuntimeAccount>,
    providers_with_accounts: BTreeSet<ProviderKind>,
    providers_by_group: BTreeMap<AccountGroupId, BTreeSet<ProviderKind>>,
    group_model_access: BTreeMap<AccountGroupId, AccountModelAccess>,
    group_fast_modes: BTreeMap<AccountGroupId, FastMode>,
    group_permissions: BTreeMap<AccountGroupId, GroupPermissions>,
}

impl RuntimeAccountDirectory {
    #[must_use]
    pub fn new(accounts: BTreeMap<ProviderAccountId, RuntimeAccount>) -> Self {
        let mut providers_with_accounts = BTreeSet::new();
        let mut providers_by_group = BTreeMap::<AccountGroupId, BTreeSet<ProviderKind>>::new();
        for account in accounts.values() {
            providers_with_accounts.insert(account.provider_kind.clone());
            for group_id in account.group_ids.iter() {
                providers_by_group
                    .entry(group_id.clone())
                    .or_default()
                    .insert(account.provider_kind.clone());
            }
        }
        Self {
            schedules: Default::default(),
            blocked_accounts: Arc::default(),
            accounts: accounts.into_iter().collect(),
            providers_with_accounts,
            providers_by_group,
            group_model_access: BTreeMap::new(),
            group_fast_modes: BTreeMap::new(),
            group_permissions: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn with_group_model_access(
        mut self,
        policies: BTreeMap<AccountGroupId, AccountModelAccess>,
    ) -> Self {
        self.group_model_access = policies;
        self
    }

    #[must_use]
    pub fn with_schedules(mut self, schedules: super::duty::AccountSchedules) -> Self {
        self.schedules = schedules;
        self
    }

    #[must_use]
    pub fn with_group_fast_modes(mut self, policies: BTreeMap<AccountGroupId, FastMode>) -> Self {
        self.group_fast_modes = policies;
        self
    }

    #[must_use]
    pub fn with_group_permissions(
        mut self,
        policies: BTreeMap<AccountGroupId, GroupPermissions>,
    ) -> Self {
        self.group_permissions = policies;
        self
    }

    fn permissions_for(&self, group: &AccountGroupId) -> GroupPermissions {
        self.group_permissions
            .get(group)
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn accounts_in_group(
        &self,
        group: &AccountGroupId,
    ) -> impl Iterator<Item = (&ProviderAccountId, &RuntimeAccount)> {
        self.accounts
            .iter()
            .filter(move |(_, account)| account.group_ids.contains(group))
    }

    #[must_use]
    pub fn account(&self, account_id: &ProviderAccountId) -> Option<&RuntimeAccount> {
        self.accounts.get(account_id)
    }

    #[must_use]
    pub fn providers_with_accounts(&self) -> &BTreeSet<ProviderKind> {
        &self.providers_with_accounts
    }

    #[must_use]
    pub fn providers_for_groups<'a>(
        &self,
        group_ids: impl IntoIterator<Item = &'a AccountGroupId>,
    ) -> BTreeSet<ProviderKind> {
        group_ids
            .into_iter()
            .filter_map(|group_id| self.providers_by_group.get(group_id))
            .flatten()
            .cloned()
            .collect()
    }
}

/// 历史请求保存的账号范围种类
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountRoutingScopeKind {
    All,
    Groups,
}

impl AccountRoutingScopeKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Groups => "groups",
        }
    }
}

/// 请求开始时冻结的分组 ID 与名称
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingGroupSnapshot {
    id: AccountGroupId,
    name: String,
}

impl RoutingGroupSnapshot {
    #[must_use]
    pub fn new(id: AccountGroupId, name: String) -> Self {
        Self { id, name }
    }

    #[must_use]
    pub const fn id(&self) -> &AccountGroupId {
        &self.id
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// 请求历史所需的完整、稳定账号范围快照
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRoutingSnapshot {
    kind: AccountRoutingScopeKind,
    groups: Arc<[RoutingGroupSnapshot]>,
}

impl AccountRoutingSnapshot {
    #[must_use]
    pub fn all() -> Self {
        Self {
            kind: AccountRoutingScopeKind::All,
            groups: Arc::from([]),
        }
    }

    #[must_use]
    pub fn groups(groups: Vec<RoutingGroupSnapshot>) -> Self {
        Self {
            kind: AccountRoutingScopeKind::Groups,
            groups: Arc::from(groups),
        }
    }

    #[must_use]
    pub const fn kind(&self) -> AccountRoutingScopeKind {
        self.kind
    }

    #[must_use]
    pub fn groups_snapshot(&self) -> &[RoutingGroupSnapshot] {
        &self.groups
    }
}

/// Key 持久 binding 编译出的账号权限
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientRoutingScope {
    AllAccounts,
    Restricted {
        bound_groups: Arc<[RoutingGroupSnapshot]>,
        enabled_group_ids: Arc<BTreeSet<AccountGroupId>>,
        provider_kinds: Arc<BTreeSet<ProviderKind>>,
    },
}

impl ClientRoutingScope {
    #[must_use]
    pub fn all_accounts() -> Self {
        Self::AllAccounts
    }

    pub fn restricted(
        bound_groups: Vec<RoutingGroupSnapshot>,
        enabled_group_ids: BTreeSet<AccountGroupId>,
        provider_kinds: BTreeSet<ProviderKind>,
    ) -> Result<Self, RoutingError> {
        if bound_groups.is_empty() {
            return Err(RoutingError::InvalidAccountScope);
        }
        Ok(Self::Restricted {
            bound_groups: Arc::from(bound_groups),
            enabled_group_ids: Arc::new(enabled_group_ids),
            provider_kinds: Arc::new(provider_kinds),
        })
    }
}

/// 一次认证随 RuntimeSnapshot 冻结的账号目录与 Key 权限
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrozenAccountScope {
    permissions: GroupPermissions,
    common_permissions: GroupPermissions,
    fast_mode_override: Option<FastMode>,
    request_profiles: BTreeMap<ProviderKind, super::OpaqueProviderData>,
    directory: Arc<RuntimeAccountDirectory>,
    client_scope: ClientRoutingScope,
    // 功能权限只收窄本次请求，不能覆盖 Key 原有的启用分组
    request_group_ids: Option<Arc<BTreeSet<AccountGroupId>>>,
    provider_kinds: Arc<BTreeSet<ProviderKind>>,
    allowed_account_ids: Option<Arc<BTreeSet<ProviderAccountId>>>,
    excluded_account_ids: Arc<BTreeSet<ProviderAccountId>>,
}

impl FrozenAccountScope {
    /// 仅用于判断是否值得缩小重查范围，不代替分组、模型与排除条件的实际授权
    #[must_use]
    pub fn account_count_upper_bound(&self) -> usize {
        let count = self.directory.accounts.len();
        self.allowed_account_ids
            .as_ref()
            .map_or(count, |ids| count.min(ids.len()))
    }

    /// 枚举冻结权限实际允许的账号，保留所有分组和请求局部约束
    pub fn allowed_account_ids(&self) -> impl Iterator<Item = &ProviderAccountId> {
        let restricted = self.allowed_account_ids.as_deref();
        let all = restricted.is_none().then(|| self.directory.accounts.keys());
        restricted
            .into_iter()
            .flatten()
            .chain(all.into_iter().flatten())
            .filter(|id| self.allows(id))
    }

    /// 共享 Key 删除最后一个分组后保持空池，不得回退到全池
    #[must_use]
    pub fn requiring_groups(mut self) -> Self {
        if matches!(self.client_scope, ClientRoutingScope::AllAccounts) {
            self.provider_kinds = Arc::default();
        }
        self
    }

    /// 附加整把 Key 的功能限制
    #[must_use]
    pub const fn with_permissions(mut self, permissions: GroupPermissions) -> Self {
        self.permissions.restrict(permissions);
        self.common_permissions.restrict(permissions);
        self
    }

    #[must_use]
    pub const fn permissions(&self) -> GroupPermissions {
        self.permissions
    }

    #[must_use]
    pub const fn common_permissions(&self) -> GroupPermissions {
        self.common_permissions
    }

    /// 同一次请求逐项收窄启用分组，保留原始绑定用于历史记录和插件上下文
    pub fn for_feature(&self, feature: GroupFeature) -> Result<Self, GroupFeature> {
        if !self.permissions.allows(feature) {
            return Err(feature);
        }
        let mut scope = self.clone();
        if !self.common_permissions.allows(feature)
            && let Some(groups) = &mut scope.request_group_ids
        {
            let ids = Arc::make_mut(groups);
            ids.retain(|id| self.directory.permissions_for(id).allows(feature));
            let providers = self.directory.providers_for_groups(ids.iter());
            Arc::make_mut(&mut scope.provider_kinds).retain(|kind| providers.contains(kind));
            let (mut any, mut all) = GroupPermissions::aggregate(
                ids.iter().map(|id| self.directory.permissions_for(id)),
            );
            any.restrict(self.permissions);
            all.restrict(self.permissions);
            scope.permissions = any;
            scope.common_permissions = all;
        }
        Ok(scope)
    }

    pub(crate) fn needs_generation_filter(&self) -> bool {
        !self.common_permissions.image_generation || !self.common_permissions.subagents
    }

    /// 与 Key 授权范围一同冻结；具体字段只由对应 Provider 解释
    #[must_use]
    pub fn with_request_profiles(
        mut self,
        profiles: BTreeMap<ProviderKind, super::OpaqueProviderData>,
    ) -> Self {
        self.request_profiles = profiles;
        self
    }

    #[must_use]
    pub fn request_profile(&self, provider: &ProviderKind) -> Option<&super::OpaqueProviderData> {
        self.request_profiles.get(provider)
    }

    #[must_use]
    pub fn request_profiles(&self) -> &BTreeMap<ProviderKind, super::OpaqueProviderData> {
        &self.request_profiles
    }

    /// 显式请求覆盖独立于分组策略；None 表示按选中账号的有效分组计算
    #[must_use]
    pub const fn with_fast_mode_override(mut self, fast_mode: Option<FastMode>) -> Self {
        self.fast_mode_override = fast_mode;
        self
    }

    #[must_use]
    pub const fn fast_mode_override(&self) -> Option<FastMode> {
        self.fast_mode_override
    }

    /// 只合并当前 Key 授权该账号与模型的启用分组，换号仍使用同一冻结目录
    #[must_use]
    pub fn fast_mode_for_account(
        &self,
        account_id: &ProviderAccountId,
        upstream_model: &str,
    ) -> FastMode {
        if let Some(mode) = self.fast_mode_override {
            return mode;
        }
        self.groups_for_model(account_id, upstream_model)
            .filter_map(|id| self.directory.group_fast_modes.get(id))
            .fold(FastMode::Default, |mode, other| mode.merge(*other))
    }

    #[must_use]
    pub fn new(directory: Arc<RuntimeAccountDirectory>, client_scope: ClientRoutingScope) -> Self {
        let (provider_kinds, request_group_ids) = match &client_scope {
            // 安装新平台不能扩大存量 Key 的权限，插件账号须由已启用的绑定组授权
            ClientRoutingScope::AllAccounts => (
                Arc::new(
                    directory
                        .providers_with_accounts
                        .iter()
                        .filter(|provider| !provider.is_plugin())
                        .cloned()
                        .collect(),
                ),
                None,
            ),
            ClientRoutingScope::Restricted {
                provider_kinds,
                enabled_group_ids,
                ..
            } => (
                Arc::clone(provider_kinds),
                Some(Arc::clone(enabled_group_ids)),
            ),
        };
        let (permissions, common_permissions) = match &client_scope {
            ClientRoutingScope::AllAccounts => {
                (GroupPermissions::default(), GroupPermissions::default())
            }
            ClientRoutingScope::Restricted {
                enabled_group_ids, ..
            } => GroupPermissions::aggregate(
                enabled_group_ids
                    .iter()
                    .map(|id| directory.permissions_for(id)),
            ),
        };
        Self {
            permissions,
            common_permissions,
            fast_mode_override: None,
            request_profiles: BTreeMap::new(),
            directory,
            client_scope,
            request_group_ids,
            provider_kinds,
            allowed_account_ids: None,
            excluded_account_ids: Arc::default(),
        }
    }

    /// 在已经冻结的 Key 范围内施加一次请求局部的 Provider/账号交集
    ///
    /// 空集合表示该维度不额外收窄；非空集合即使没有有效交集也保持为空，
    /// 不能回退为父请求的完整范围
    #[must_use]
    pub fn restricted_to(
        &self,
        providers: &BTreeSet<ProviderKind>,
        accounts: &BTreeSet<ProviderAccountId>,
    ) -> Self {
        let mut restricted = self.clone();
        let mut provider_kinds = self.provider_kinds.as_ref().clone();
        if !providers.is_empty() {
            provider_kinds.retain(|provider| providers.contains(provider));
        }
        if !accounts.is_empty() {
            let allowed_account_ids = accounts
                .iter()
                .filter(|account| self.allows(account))
                .cloned()
                .collect::<BTreeSet<_>>();
            provider_kinds.retain(|provider| {
                allowed_account_ids.iter().any(|account| {
                    self.directory
                        .account(account)
                        .is_some_and(|entry| entry.provider_kind() == provider)
                })
            });
            restricted.allowed_account_ids = Some(Arc::new(allowed_account_ids));
        }
        restricted.provider_kinds = Arc::new(provider_kinds);
        restricted
    }

    pub(crate) fn excluding_provider(&self, provider: &ProviderKind) -> Self {
        let mut restricted = self.clone();
        Arc::make_mut(&mut restricted.provider_kinds).remove(provider);
        restricted
    }

    /// 排除父 attempt 当前已经持有的账号，避免嵌套调用形成账号 lease 自等待
    #[must_use]
    pub fn excluding_account(&self, account: ProviderAccountId) -> Self {
        let mut restricted = self.clone();
        restricted.exclude_accounts([account]);
        restricted
    }

    pub(crate) fn exclude_accounts(
        &mut self,
        accounts: impl IntoIterator<Item = ProviderAccountId>,
    ) {
        Arc::make_mut(&mut self.excluded_account_ids).extend(accounts);
    }

    /// 仅判断目录中的账号是否已不属于 Key 的任何启用分组，不用于请求准入
    #[must_use]
    pub fn excluded_by_client_groups(&self, account_id: &ProviderAccountId) -> bool {
        let ClientRoutingScope::Restricted {
            enabled_group_ids, ..
        } = &self.client_scope
        else {
            return false;
        };
        self.directory
            .account(account_id)
            .is_some_and(|account| account.group_ids().is_disjoint(enabled_group_ids))
    }

    #[must_use]
    pub fn allows(&self, account_id: &ProviderAccountId) -> bool {
        self.allows_with_policy(account_id, |_| true)
    }

    fn allows_with_policy(
        &self,
        account_id: &ProviderAccountId,
        accepts: impl Fn(&AccountModelAccess) -> bool,
    ) -> bool {
        let Some(account) = self.allowed_account(account_id) else {
            return false;
        };
        accepts(account.model_access())
            && (self.request_group_ids.is_none()
                || self.matching_groups(account, accepts).next().is_some())
    }

    fn allowed_account(&self, account_id: &ProviderAccountId) -> Option<&RuntimeAccount> {
        let account = self.directory.account(account_id)?;
        if self.directory.blocked_accounts.contains(account_id)
            || self.excluded_account_ids.contains(account_id)
            || !self.provider_kinds.contains(account.provider_kind())
            || self
                .allowed_account_ids
                .as_ref()
                .is_some_and(|accounts| !accounts.contains(account_id))
        {
            return None;
        }
        Some(account)
    }

    fn matching_groups<'a>(
        &'a self,
        account: &'a RuntimeAccount,
        accepts: impl Fn(&AccountModelAccess) -> bool + 'a,
    ) -> impl Iterator<Item = &'a AccountGroupId> {
        let enabled = self.request_group_ids.as_deref();
        account.group_ids().iter().filter(move |id| {
            enabled.is_some_and(|groups| groups.contains(*id))
                && self
                    .directory
                    .group_model_access
                    .get(*id)
                    .is_none_or(&accepts)
        })
    }

    #[must_use]
    pub fn allows_model(&self, account_id: &ProviderAccountId, upstream_model: &str) -> bool {
        self.allows_with_policy(account_id, |access| access.allows(upstream_model))
    }

    /// 仅返回同时授权本次请求、目标账号和实际型号的分组，供发送前复核
    pub fn groups_for_model<'a>(
        &'a self,
        account_id: &ProviderAccountId,
        upstream_model: &'a str,
    ) -> impl Iterator<Item = &'a AccountGroupId> {
        self.groups_for_target(account_id, Some(upstream_model))
    }

    /// 无模型端点与原生账号检查共用同一未指定型号授权规则
    pub fn groups_for_unidentified_model(
        &self,
        account_id: &ProviderAccountId,
    ) -> impl Iterator<Item = &AccountGroupId> {
        self.groups_for_target(account_id, None)
    }

    fn groups_for_target<'a>(
        &'a self,
        account_id: &ProviderAccountId,
        upstream_model: Option<&'a str>,
    ) -> impl Iterator<Item = &'a AccountGroupId> {
        self.allowed_account(account_id)
            .filter(|account| account.model_access().allows_optional_model(upstream_model))
            .into_iter()
            .flat_map(move |account| {
                self.matching_groups(account, move |access| {
                    access.allows_optional_model(upstream_model)
                })
            })
    }

    /// 不猜测原生端点的默认模型，账号与授权它的分组均须允许任意模型
    #[must_use]
    pub fn allows_unidentified_model(&self, account_id: &ProviderAccountId) -> bool {
        self.allows_with_policy(account_id, |access| access.allows_optional_model(None))
    }

    /// 同一个账号和授权该账号的同一个分组须同时允许请求型号和实际执行型号
    pub(crate) fn allows_model_pair(
        &self,
        account: &ProviderAccountId,
        requested: &str,
        actual: &str,
    ) -> bool {
        self.allows_with_policy(account, |access| {
            access.allows(requested) && access.allows(actual)
        })
    }

    /// 只报告所有已启用绑定分组均明确拒绝模型的情况，空池沿用原路由错误
    #[must_use]
    pub fn groups_deny_model(&self, upstream_model: Option<&str>) -> bool {
        let Some(enabled_group_ids) = &self.request_group_ids else {
            return false;
        };
        !enabled_group_ids.is_empty()
            && enabled_group_ids.iter().all(|id| {
                self.directory
                    .group_model_access
                    .get(id)
                    .is_some_and(|access| !access.allows_optional_model(upstream_model))
            })
    }

    /// 目录按整个授权账号池过滤，不能只看用于获取元数据的账号政策
    #[must_use]
    pub fn allows_provider_model(&self, provider: &ProviderKind, upstream_model: &str) -> bool {
        self.provider_kinds.contains(provider)
            && self.directory.accounts.iter().any(|(id, account)| {
                account.provider_kind() == provider && self.allows_model(id, upstream_model)
            })
    }

    #[must_use]
    pub fn provider_kinds(&self) -> &BTreeSet<ProviderKind> {
        &self.provider_kinds
    }

    /// 返回冻结目录中账号所属 Provider；调用方仍须另行检查 [`Self::allows`]
    #[must_use]
    pub fn account_provider(&self, account_id: &ProviderAccountId) -> Option<&ProviderKind> {
        self.directory
            .account(account_id)
            .map(RuntimeAccount::provider_kind)
    }

    #[must_use]
    pub fn routing_snapshot(&self) -> AccountRoutingSnapshot {
        match &self.client_scope {
            ClientRoutingScope::AllAccounts => AccountRoutingSnapshot::all(),
            ClientRoutingScope::Restricted { bound_groups, .. } => {
                AccountRoutingSnapshot::groups(bound_groups.to_vec())
            }
        }
    }

    #[must_use]
    pub const fn directory(&self) -> &Arc<RuntimeAccountDirectory> {
        &self.directory
    }
}
