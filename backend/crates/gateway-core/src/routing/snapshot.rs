//! 编译运行快照，按冻结的账号范围生成可见目录与执行计划

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::num::NonZeroU32;
use std::sync::Arc;

use futures::future::BoxFuture;

use crate::account::{FastMode, GroupPermissions, ProviderAccountId};
use crate::concurrency::ConcurrencyQueuePolicy;
use crate::operation::{Operation, OperationKind};
use crate::policy::{
    ClientApiKeyId, ClientKeyValidity, ClientPeerSharing, ClientPolicy, CodexClientMinVersions,
    PlaintextClientApiKey, RateLimits,
};
use crate::settings::{SettingsValues, compiled::CompiledSettings};
use crate::validation::RoutingError;

use super::{
    AccountGroupId, ClientRoutingScope, ConfigRevision, DirectAccountModel, FrozenAccountScope,
    ModelCapabilities, ModelCatalogFilter, ProviderCandidate, ProviderCatalogGeneration,
    ProviderCatalogPort, ProviderKind, ProviderModel, ProviderOrigin, PublicModelId,
    RoutingContext, RoutingGroupSnapshot, RoutingPlan, RuntimeAccount, RuntimeAccountDirectory,
    UpstreamModelId,
};

const MAXIMUM_SNAPSHOT_STABILITY_ATTEMPTS: usize = 4;
const MAXIMUM_MODEL_MAPPING_DEPTH: usize = 20;

// 限定名只能作为终点，循环和超长链不能进入未知模型透传
fn configured_model<'a>(requested: &'a str, settings: &'a SettingsValues) -> Option<&'a str> {
    let mut current = requested;
    for _ in 0..MAXIMUM_MODEL_MAPPING_DEPTH {
        let Some(target) = settings.model_mappings.get(current) else {
            return Some(current);
        };
        if PublicModelId::qualified(current) {
            return None;
        }
        current = target;
    }
    None
}

pub(super) enum ModelTarget<'a> {
    Builtin(&'a str),
    Plugin(super::extensions::QualifiedModel<'a>),
}

impl<'a> ModelTarget<'a> {
    pub(super) fn upstream(&self) -> &'a str {
        match self {
            Self::Builtin(name) => name,
            Self::Plugin(model) => model.target.as_str(),
        }
    }
}

type ModelCatalogAccounts =
    BTreeMap<ProviderKind, Arc<BTreeMap<String, Arc<BTreeSet<ProviderAccountId>>>>>;

/// Store 读取到的一个启用 Client API Key 策略事实
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotClientPolicyFacts {
    validity: ClientKeyValidity,
    peer_sharing: ClientPeerSharing,
    name_snapshot: Option<String>,
    request_profiles: BTreeMap<ProviderKind, crate::account::OpaqueProviderData>,
    key_id: ClientApiKeyId,
    plaintext_key: PlaintextClientApiKey,
    group_ids: Vec<AccountGroupId>,
    limits: RateLimits,
}

impl SnapshotClientPolicyFacts {
    #[must_use]
    pub const fn with_peer_sharing(mut self, sharing: ClientPeerSharing) -> Self {
        self.peer_sharing = sharing;
        self
    }

    #[must_use]
    pub const fn with_validity(mut self, validity: ClientKeyValidity) -> Self {
        self.validity = validity;
        self
    }

    #[must_use]
    pub fn with_name_snapshot(mut self, name: Option<String>) -> Self {
        self.name_snapshot = name;
        self
    }

    #[must_use]
    pub fn with_request_profiles(
        mut self,
        profiles: BTreeMap<ProviderKind, crate::account::OpaqueProviderData>,
    ) -> Self {
        self.request_profiles = profiles;
        self
    }

    #[must_use]
    pub fn new(
        key_id: ClientApiKeyId,
        plaintext_key: PlaintextClientApiKey,
        group_ids: Vec<AccountGroupId>,
        limits: RateLimits,
    ) -> Self {
        Self {
            validity: ClientKeyValidity::default(),
            peer_sharing: ClientPeerSharing::default(),
            key_id,
            name_snapshot: None,
            request_profiles: BTreeMap::new(),
            plaintext_key,
            group_ids,
            limits,
        }
    }
}

/// Store 读取到的账号分组事实
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotAccountGroupFacts {
    model_access: crate::account::AccountModelAccess,
    permissions: GroupPermissions,
    fast_mode: FastMode,
    id: AccountGroupId,
    name: String,
    enabled: bool,
}

impl SnapshotAccountGroupFacts {
    #[must_use]
    pub fn with_model_access(mut self, model_access: crate::account::AccountModelAccess) -> Self {
        self.model_access = model_access;
        self
    }

    #[must_use]
    pub const fn with_permissions(mut self, permissions: GroupPermissions) -> Self {
        self.permissions = permissions;
        self
    }

    #[must_use]
    pub const fn with_fast_mode(mut self, fast_mode: FastMode) -> Self {
        self.fast_mode = fast_mode;
        self
    }

    #[must_use]
    pub fn new(id: AccountGroupId, name: String, enabled: bool) -> Self {
        Self {
            model_access: crate::account::AccountModelAccess::all(),
            id,
            name,
            enabled,
            permissions: GroupPermissions::default(),
            fast_mode: FastMode::Default,
        }
    }
}

/// Store 读取到的账号及其固有 Provider 事实
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotProviderAccountFacts {
    account_id: ProviderAccountId,
    provider_kind: String,
    model_access: crate::account::AccountModelAccess,
    authentication_kind: String,
}

impl SnapshotProviderAccountFacts {
    #[must_use]
    pub fn new(account_id: ProviderAccountId, provider_kind: impl Into<String>) -> Self {
        Self {
            account_id,
            provider_kind: provider_kind.into(),
            model_access: crate::account::AccountModelAccess::all(),
            authentication_kind: String::new(),
        }
    }
}

impl SnapshotProviderAccountFacts {
    #[must_use]
    pub fn with_authentication_kind(mut self, authentication_kind: String) -> Self {
        self.authentication_kind = authentication_kind;
        self
    }

    #[must_use]
    pub fn with_model_access(mut self, model_access: crate::account::AccountModelAccess) -> Self {
        self.model_access = model_access;
        self
    }
}

/// Store 读取到的一条分组成员关系
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotAccountGroupMemberFacts {
    group_id: AccountGroupId,
    account_id: ProviderAccountId,
}

impl SnapshotAccountGroupMemberFacts {
    #[must_use]
    pub const fn new(group_id: AccountGroupId, account_id: ProviderAccountId) -> Self {
        Self {
            group_id,
            account_id,
        }
    }
}

/// 一次一致性读取产生的全部 RuntimeSnapshot 持久事实
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotFacts {
    blocked_accounts: Arc<HashSet<ProviderAccountId>>,
    schedules: crate::account::duty::AccountSchedules,
    config_revision: ConfigRevision,
    observed_current_revision: ConfigRevision,
    settings: SettingsValues,
    client_policies: Vec<SnapshotClientPolicyFacts>,
    account_groups: Vec<SnapshotAccountGroupFacts>,
    provider_accounts: Vec<SnapshotProviderAccountFacts>,
    group_memberships: Vec<SnapshotAccountGroupMemberFacts>,
}

impl SnapshotFacts {
    #[must_use]
    pub fn new(
        config_revision: ConfigRevision,
        observed_current_revision: ConfigRevision,
        settings: SettingsValues,
        client_policies: Vec<SnapshotClientPolicyFacts>,
        account_groups: Vec<SnapshotAccountGroupFacts>,
        provider_accounts: Vec<SnapshotProviderAccountFacts>,
        group_memberships: Vec<SnapshotAccountGroupMemberFacts>,
    ) -> Self {
        Self {
            config_revision,
            observed_current_revision,
            blocked_accounts: Arc::default(),
            schedules: Default::default(),
            settings,
            client_policies,
            account_groups,
            provider_accounts,
            group_memberships,
        }
    }

    #[must_use]
    pub const fn config_revision(&self) -> ConfigRevision {
        self.config_revision
    }

    #[must_use]
    pub fn with_blocked_accounts(mut self, accounts: HashSet<ProviderAccountId>) -> Self {
        self.blocked_accounts = Arc::new(accounts);
        self
    }

    #[must_use]
    pub fn with_schedules(mut self, schedules: crate::account::duty::AccountSchedules) -> Self {
        self.schedules = schedules;
        self
    }

    #[must_use]
    pub const fn observed_current_revision(&self) -> ConfigRevision {
        self.observed_current_revision
    }
}

/// 不泄漏持久化实现细节的 Snapshot store 错误
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("runtime snapshot store is unavailable")]
pub struct SnapshotStoreError;

impl SnapshotStoreError {
    #[must_use]
    pub const fn unavailable() -> Self {
        Self
    }
}

/// RuntimeSnapshot 持久事实的数据库中立端口
pub trait SnapshotStorePort: Send + Sync {
    fn load_snapshot_facts(&self) -> BoxFuture<'_, Result<SnapshotFacts, SnapshotStoreError>>;

    fn current_config_revision(&self) -> BoxFuture<'_, Result<ConfigRevision, SnapshotStoreError>>;
}

/// 快照未发布时可安全记录的稳定错误
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RuntimeSnapshotCompileError {
    #[error("runtime extensions could not be prepared")]
    ExtensionsUnavailable,
    #[error("runtime snapshot store is unavailable")]
    StoreUnavailable,
    #[error("runtime configuration changed while the snapshot was loading")]
    RevisionChanged,
    #[error("runtime snapshot contains invalid frozen data")]
    InvalidData,
    #[error("provider model catalog changed while the snapshot was compiling")]
    CatalogChanged,
}

/// 已选账号和长连接读取最新权限，冻结的调度目录只保留编译时的同一份集合。
/// 初始状态或配置失效时不允许任何账号出站。
#[derive(Clone, Default)]
pub(crate) struct AccountOutboundSnapshot {
    current: Arc<std::sync::RwLock<Option<Arc<HashSet<ProviderAccountId>>>>>,
}

impl AccountOutboundSnapshot {
    pub(crate) fn policy(&self) -> crate::account::AccountOutboundPolicy {
        let current = Arc::clone(&self.current);
        crate::account::AccountOutboundPolicy::new(move |id| {
            current
                .read()
                .is_ok_and(|state| state.as_ref().is_some_and(|blocked| !blocked.contains(id)))
        })
    }

    pub(crate) fn replace(&self, blocked: Option<Arc<HashSet<ProviderAccountId>>>) {
        *self
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = blocked;
    }
}

/// Store 一致性事实与 Provider 实时目录的唯一快照编译器
#[derive(Clone)]
pub struct RuntimeSnapshotCompiler {
    pub(crate) outbound: AccountOutboundSnapshot,
    store: Arc<dyn SnapshotStorePort>,
    privacy_compiler: Option<Arc<dyn crate::settings::privacy::PrivacyPolicyCompiler>>,
    catalogs: Arc<dyn ProviderCatalogPort>,
    extensions: Option<Arc<dyn crate::routing::extensions::ExtensionPreparationPort>>,
}

impl RuntimeSnapshotCompiler {
    #[must_use]
    pub fn new(store: Arc<dyn SnapshotStorePort>, catalogs: Arc<dyn ProviderCatalogPort>) -> Self {
        Self {
            store,
            outbound: Default::default(),
            privacy_compiler: None,
            catalogs,
            extensions: None,
        }
    }

    #[must_use]
    pub fn with_extensions(
        mut self,
        extensions: Arc<dyn crate::routing::extensions::ExtensionPreparationPort>,
    ) -> Self {
        self.extensions = Some(extensions);
        self
    }

    #[must_use]
    pub fn with_privacy_compiler(
        mut self,
        compiler: Arc<dyn crate::settings::privacy::PrivacyPolicyCompiler>,
    ) -> Self {
        self.privacy_compiler = Some(compiler);
        self
    }

    pub(crate) fn store(&self) -> Arc<dyn SnapshotStorePort> {
        Arc::clone(&self.store)
    }

    pub(crate) fn provider_catalog_generations(
        &self,
    ) -> BTreeMap<ProviderKind, ProviderCatalogGeneration> {
        self.catalogs.catalog_generations()
    }

    /// 读取一个 revision，并为已注册 Provider 查询实时模型目录
    pub async fn compile(&self) -> Result<RuntimeSnapshot, RuntimeSnapshotCompileError> {
        self.compile_inner(None, true).await
    }

    /// 配置提交复用同一扩展集合的已发布目录，目录留待对账刷新
    pub(crate) async fn compile_with_cached_catalog(
        &self,
        previous: &RuntimeSnapshot,
    ) -> Result<RuntimeSnapshot, RuntimeSnapshotCompileError> {
        self.compile_inner(Some(previous), false).await
    }

    /// 刷新目录，单个 Provider 读取失败时保留同一扩展集合的已知模型归属
    pub(crate) async fn compile_with_catalog_fallback(
        &self,
        previous: &RuntimeSnapshot,
    ) -> Result<RuntimeSnapshot, RuntimeSnapshotCompileError> {
        self.compile_inner(Some(previous), true).await
    }

    async fn compile_inner(
        &self,
        previous: Option<&RuntimeSnapshot>,
        refresh_catalog: bool,
    ) -> Result<RuntimeSnapshot, RuntimeSnapshotCompileError> {
        // 同一配置 revision 的重试复用扩展候选，保留插件策略的发布一致性
        let mut prepared_extensions: Option<(
            ConfigRevision,
            crate::routing::extensions::ExtensionSetReference,
        )> = None;
        let mut instability = RuntimeSnapshotCompileError::CatalogChanged;
        for _ in 0..MAXIMUM_SNAPSHOT_STABILITY_ATTEMPTS {
            let facts = self
                .store
                .load_snapshot_facts()
                .await
                .map_err(|_| RuntimeSnapshotCompileError::StoreUnavailable)?;
            if facts.config_revision != facts.observed_current_revision {
                // 并发提交使本轮事实过期时重读完整快照，不能混用不同版本的权限
                instability = RuntimeSnapshotCompileError::RevisionChanged;
                continue;
            }
            // 目录发现本身也会向上游发送请求，先按已确认版本切换出站权限。
            self.outbound
                .replace(Some(Arc::clone(&facts.blocked_accounts)));
            let revision = facts.config_revision;
            let extensions = match &self.extensions {
                Some(preparer) => {
                    let must_prepare =
                        prepared_extensions
                            .as_ref()
                            .is_none_or(|(prepared_revision, prepared)| {
                                *prepared_revision != revision || !prepared.is_ready()
                            });
                    if must_prepare {
                        let prepared = match preparer
                            .prepare_with_request_body_limit(
                                revision,
                                usize::try_from(
                                    facts.settings.responses_max_decompressed_body_bytes,
                                )
                                .unwrap_or(usize::MAX),
                            )
                            .await
                        {
                            Ok(prepared) => prepared,
                            Err(_) => {
                                // 扩展读取也可能遇到并发提交；只有版本已变才重读事实
                                let observed =
                                    self.store.current_config_revision().await.map_err(|_| {
                                        RuntimeSnapshotCompileError::StoreUnavailable
                                    })?;
                                if observed == revision {
                                    return Err(RuntimeSnapshotCompileError::ExtensionsUnavailable);
                                }
                                instability = RuntimeSnapshotCompileError::RevisionChanged;
                                continue;
                            }
                        };
                        prepared_extensions = Some((revision, prepared));
                    }
                    prepared_extensions
                        .as_ref()
                        .map(|(_, prepared)| prepared.clone())
                }
                None => None,
            };
            let catalogs = &self.catalogs;
            let catalog_generations = catalogs.catalog_generations();
            let provider_kinds = catalog_generations.keys().cloned().collect();
            let cached = previous.filter(|previous| {
                previous.extensions().map(|set| set.id()) == extensions.as_ref().map(|set| set.id())
            });
            let snapshot = compile_runtime_snapshot(
                facts,
                catalogs.as_ref(),
                provider_kinds,
                cached,
                refresh_catalog,
                self.privacy_compiler.clone(),
            )
            .await?;
            let observed_generations = catalogs.catalog_generations();
            if catalog_generations == observed_generations {
                if extensions.is_some()
                    && self
                        .store
                        .current_config_revision()
                        .await
                        .map_err(|_| RuntimeSnapshotCompileError::StoreUnavailable)?
                        != revision
                {
                    instability = RuntimeSnapshotCompileError::RevisionChanged;
                    continue;
                }
                let snapshot = snapshot
                    .with_provider_catalog_generations(if cached.is_some() && !refresh_catalog {
                        BTreeMap::new()
                    } else {
                        observed_generations
                    })
                    .with_extensions(extensions);
                catalogs.prepare_registry(&snapshot);
                return Ok(snapshot);
            }
            instability = RuntimeSnapshotCompileError::CatalogChanged;
        }
        Err(instability)
    }
}

async fn compile_runtime_snapshot(
    facts: SnapshotFacts,
    catalogs: &dyn ProviderCatalogPort,
    provider_kinds: Vec<ProviderKind>,
    previous: Option<&RuntimeSnapshot>,
    refresh_catalog: bool,
    privacy_compiler: Option<Arc<dyn crate::settings::privacy::PrivacyPolicyCompiler>>,
) -> Result<RuntimeSnapshot, RuntimeSnapshotCompileError> {
    // 目录读取失败不能抹掉已知归属；成功返回空目录则仍是权威的模型撤回
    let mut provider_models = Vec::new();
    let mut catalog_accounts = BTreeMap::new();
    let mut exhaustive_provider_catalogs = BTreeSet::new();
    for provider in &provider_kinds {
        let models = if refresh_catalog || previous.is_none() {
            catalogs.query_model_capabilities(provider).await.ok()
        } else {
            None
        };
        if let Some(previous) = previous.filter(|_| models.is_none()) {
            if let Some(accounts) = previous.model_catalog_accounts.get(provider) {
                catalog_accounts.insert(provider.clone(), Arc::clone(accounts));
            }
            if previous.exhaustive_provider_catalogs.contains(provider) {
                exhaustive_provider_catalogs.insert(provider.clone());
            }
            if let Some(models) = previous.provider_models.get(provider) {
                provider_models.extend(models.iter().map(|(model, capabilities)| {
                    let compiled =
                        ProviderModel::new(provider.clone(), model.clone(), capabilities.clone());
                    match previous
                        .provider_model_presentations
                        .get(provider)
                        .and_then(|presentations| presentations.get(model))
                    {
                        Some(presentation) => compiled.with_presentation(presentation.clone()),
                        None => compiled,
                    }
                }));
            }
            continue;
        }
        let Some(models) = models else {
            continue;
        };
        if catalogs.model_catalog_is_exhaustive(provider) {
            exhaustive_provider_catalogs.insert(provider.clone());
        }
        let mut sources = BTreeMap::new();
        provider_models.extend(models.into_iter().map(|model| {
            let compiled = ProviderModel::new(
                provider.clone(),
                model.upstream_model().clone(),
                model.capabilities().clone(),
            );
            let compiled = match model.presentation().cloned() {
                Some(presentation) => compiled.with_presentation(presentation),
                None => compiled,
            };
            if let Some(accounts) = model.catalog_accounts {
                sources.insert(compiled.upstream_model().as_str().to_owned(), accounts);
            }
            compiled
        }));
        if !sources.is_empty() {
            catalog_accounts.insert(provider.clone(), Arc::new(sources));
        }
    }

    let mut groups = BTreeMap::new();
    for group in facts.account_groups {
        if group.name.trim() != group.name
            || group.name.is_empty()
            || group.name.chars().count() > 100
            || group.name.chars().any(char::is_control)
            || groups.insert(group.id.clone(), group).is_some()
        {
            return Err(RuntimeSnapshotCompileError::InvalidData);
        }
    }

    let mut account_groups = BTreeMap::<ProviderAccountId, BTreeSet<AccountGroupId>>::new();
    let mut accounts = BTreeMap::new();
    for account in facts.provider_accounts {
        let provider_kind = ProviderKind::new(account.provider_kind)
            .map_err(|_| RuntimeSnapshotCompileError::InvalidData)?;
        let direct_account =
            catalogs.is_direct_account(&provider_kind, &account.authentication_kind);
        // 账号归属独立于当前执行器集合；Provider 撤下后仍保留账号和分组，路由只选已注册执行器
        if accounts
            .insert(
                account.account_id.clone(),
                RuntimeAccount::new(provider_kind, BTreeSet::new())
                    .with_model_access(account.model_access)
                    .with_direct_authentication_kind(
                        direct_account.then_some(account.authentication_kind),
                    ),
            )
            .is_some()
        {
            return Err(RuntimeSnapshotCompileError::InvalidData);
        }
        account_groups.insert(account.account_id, BTreeSet::new());
    }
    let mut memberships = BTreeSet::new();
    for membership in facts.group_memberships {
        if !groups.contains_key(&membership.group_id)
            || !accounts.contains_key(&membership.account_id)
            || !memberships.insert((membership.group_id.clone(), membership.account_id.clone()))
        {
            return Err(RuntimeSnapshotCompileError::InvalidData);
        }
        account_groups
            .get_mut(&membership.account_id)
            .ok_or(RuntimeSnapshotCompileError::InvalidData)?
            .insert(membership.group_id);
    }
    for (account_id, group_ids) in account_groups {
        let account = accounts
            .get_mut(&account_id)
            .ok_or(RuntimeSnapshotCompileError::InvalidData)?;
        *account = RuntimeAccount::new(account.provider_kind().clone(), group_ids)
            .with_model_access(account.model_access().clone())
            .with_direct_authentication_kind(
                account.direct_authentication_kind().map(str::to_owned),
            );
    }
    // 整份快照共享分组模型政策；默认规则无需为每个 Key 或成员复制
    let group_model_access = groups
        .values_mut()
        .filter(|group| {
            group.enabled
                && group.model_access.mode() != crate::account::AccountModelAccessMode::All
        })
        .map(|group| (group.id.clone(), std::mem::take(&mut group.model_access)))
        .collect();
    let mut account_directory = RuntimeAccountDirectory::new(accounts)
        .with_schedules(facts.schedules)
        .with_group_model_access(group_model_access)
        .with_group_permissions(
            groups
                .values()
                .filter(|group| group.enabled && group.permissions != GroupPermissions::default())
                .map(|group| (group.id.clone(), group.permissions))
                .collect(),
        )
        .with_group_fast_modes(
            groups
                .values()
                .filter(|group| group.enabled && group.fast_mode != FastMode::Default)
                .map(|group| (group.id.clone(), group.fast_mode))
                .collect(),
        );
    account_directory.blocked_accounts = facts.blocked_accounts;
    let account_directory = Arc::new(account_directory);

    let mut client_policies = Vec::with_capacity(facts.client_policies.len());
    for policy in facts.client_policies {
        let account_scope = if policy.group_ids.is_empty() {
            FrozenAccountScope::new(
                Arc::clone(&account_directory),
                ClientRoutingScope::all_accounts(),
            )
        } else {
            let mut seen = BTreeSet::new();
            let mut bound_groups = Vec::with_capacity(policy.group_ids.len());
            let mut enabled_group_ids = BTreeSet::new();
            for group_id in policy.group_ids {
                if !seen.insert(group_id.clone()) {
                    return Err(RuntimeSnapshotCompileError::InvalidData);
                }
                let group = groups
                    .get(&group_id)
                    .ok_or(RuntimeSnapshotCompileError::InvalidData)?;
                bound_groups.push(RoutingGroupSnapshot::new(
                    group.id.clone(),
                    group.name.clone(),
                ));
                if group.enabled {
                    enabled_group_ids.insert(group_id);
                }
            }
            bound_groups.sort_by(|left, right| left.id().cmp(right.id()));
            let provider_kinds = account_directory.providers_for_groups(&enabled_group_ids);
            FrozenAccountScope::new(
                Arc::clone(&account_directory),
                ClientRoutingScope::restricted(bound_groups, enabled_group_ids, provider_kinds)
                    .map_err(|_| RuntimeSnapshotCompileError::InvalidData)?,
            )
        };
        client_policies.push(
            ClientPolicy::new(
                policy.key_id,
                policy.plaintext_key,
                Arc::new(account_scope.with_request_profiles(policy.request_profiles)),
                true,
                policy.limits,
            )
            .with_name_snapshot(policy.name_snapshot)
            .with_validity(policy.validity)
            .with_peer_sharing(policy.peer_sharing),
        );
    }

    RuntimeSnapshot::build(
        facts.config_revision,
        facts.settings,
        provider_kinds,
        provider_models,
        client_policies,
        privacy_compiler,
        previous,
    )
    .map_err(|_| RuntimeSnapshotCompileError::InvalidData)
    .map(|snapshot| {
        snapshot
            .with_account_directory(account_directory)
            .with_exhaustive_provider_catalogs(exhaustive_provider_catalogs)
            .with_model_catalog_accounts(catalog_accounts)
    })
}

/// 数据面使用的不可变配置快照
#[derive(Debug, Clone)]
pub struct RuntimeSnapshot {
    settings: Arc<CompiledSettings>,
    privacy_compiler: Option<Arc<dyn crate::settings::privacy::PrivacyPolicyCompiler>>,
    extensions: Option<crate::routing::extensions::ExtensionSetReference>,
    unavailable_models: Arc<BTreeMap<PublicModelId, BTreeSet<String>>>,
    revision: ConfigRevision,
    pub(super) providers: Arc<BTreeMap<ProviderKind, ProviderOrigin>>,
    pub(super) provider_models:
        Arc<BTreeMap<ProviderKind, BTreeMap<UpstreamModelId, ModelCapabilities>>>,
    provider_model_presentations:
        Arc<BTreeMap<ProviderKind, BTreeMap<UpstreamModelId, super::ModelPresentation>>>,
    provider_catalog_generations: Arc<BTreeMap<ProviderKind, ProviderCatalogGeneration>>,
    exhaustive_provider_catalogs: Arc<BTreeSet<ProviderKind>>,
    model_catalog_accounts: Arc<ModelCatalogAccounts>,
    account_directory: Arc<RuntimeAccountDirectory>,
    client_policies: Arc<BTreeMap<ClientApiKeyId, ClientPolicy>>,
}

impl RuntimeSnapshot {
    /// 设置事实与编译结果共享快照寿命，读取时不从执行策略反向拼装
    #[must_use]
    pub fn settings(&self) -> &SettingsValues {
        &self.settings.values
    }

    pub(crate) fn session_protection_rules(
        &self,
    ) -> Option<&Arc<crate::account::CompiledProtectionRules>> {
        self.settings.session_error_protection.as_ref()
    }

    /// 已鉴权的长连接重连复用本次快照的会话保留时长
    #[must_use]
    pub fn session_affinity_ttl(&self) -> std::time::Duration {
        self.settings
            .account_selection_policy
            .session_affinity_ttl()
    }

    pub(crate) fn resolve_settings(
        self: &Arc<Self>,
        values: &SettingsValues,
    ) -> Result<Arc<Self>, RuntimeSnapshotCompileError> {
        if self.settings() == values {
            return Ok(self.clone());
        }
        self.with_settings(values).map(Arc::new)
    }

    /// 只替换设置及其编译结果，目录、发布代次和身份事实共享原快照
    pub fn with_settings(
        &self,
        values: &SettingsValues,
    ) -> Result<Self, RuntimeSnapshotCompileError> {
        // 请求覆盖不能改变冻结的保护版本，持久快照则必须采用本次读取的版本
        let mut values = values.clone();
        values.session_error_protection_revision =
            self.settings().session_error_protection_revision;
        values.account_error_protection_revision =
            self.settings().account_error_protection_revision;
        let settings = CompiledSettings::new(
            values,
            self.privacy_compiler.as_deref(),
            Some(&self.settings),
        )
        .map_err(|_| RuntimeSnapshotCompileError::InvalidData)?;
        Ok(Self {
            settings: Arc::new(settings),
            ..self.clone()
        })
    }

    #[must_use]
    pub fn with_extensions(
        mut self,
        extensions: Option<crate::routing::extensions::ExtensionSetReference>,
    ) -> Self {
        let providers = Arc::make_mut(&mut self.providers);
        providers.retain(|_, origin| matches!(origin, ProviderOrigin::Builtin));
        if let Some(set) = &extensions {
            providers.extend(set.registered_providers().map(|entry| {
                (
                    entry.provider.clone(),
                    ProviderOrigin::Plugin {
                        instance_id: entry.owner.clone(),
                        plugin_id: entry.plugin_id.clone(),
                    },
                )
            }));
        }
        self.extensions = extensions;
        self.unavailable_models = Arc::default();
        self
    }

    /// 只沿用已发布的名称归属，不能沿用旧目标、账号或权限，也不能被排空中的旧代次影响
    pub(crate) fn isolate_failed_catalogs(&mut self, previous: &Self) {
        let (Some(next), Some(last)) = (&self.extensions, &previous.extensions) else {
            return;
        };
        if next.id() == last.id() {
            self.unavailable_models = Arc::clone(&previous.unavailable_models);
            return;
        }
        let failed = next.failed_owners();
        if failed.is_empty() {
            return;
        }
        let mut unavailable = BTreeMap::<PublicModelId, BTreeSet<String>>::new();
        let mut reserve = |id: &PublicModelId, owner: &str| {
            if failed.contains(owner) {
                unavailable
                    .entry(id.clone())
                    .or_default()
                    .insert(owner.to_owned());
            }
        };
        for (id, owners) in previous.unavailable_models.iter() {
            for owner in owners {
                reserve(id, owner);
            }
        }
        for alias in last.effective_model_aliases() {
            if !previous.unavailable_models.contains_key(&alias.id) {
                reserve(&alias.id, &alias.owner);
            }
        }
        for model in last.models() {
            reserve(&model.id, &model.owner);
        }
        self.unavailable_models = Arc::new(unavailable);
    }

    #[must_use]
    pub const fn extensions(&self) -> Option<&crate::routing::extensions::ExtensionSetReference> {
        self.extensions.as_ref()
    }

    pub(super) fn contributed_models(&self) -> &[super::ContributedModel] {
        self.extensions.as_ref().map_or(&[], |set| set.models())
    }

    fn contributed_model_allowed(
        &self,
        model: &super::ContributedModel,
        scope: &FrozenAccountScope,
    ) -> bool {
        let Some(target) = self.model_target(model.id.as_str()) else {
            return false;
        };
        let Some(registration) = self.registry().get(&model.provider) else {
            return false;
        };
        if !registration.owns(&model.id, &target)
            || registration
                .origin
                .instance_id()
                .is_some_and(|owner| owner != model.owner)
        {
            return false;
        }
        Self::authorized_source_accounts(&model.provider, target.upstream(), &model.accounts, scope)
            .next()
            .is_some()
    }

    pub(crate) fn contributed_models_for_scope(
        &self,
        provider: &ProviderKind,
        scope: &FrozenAccountScope,
        protocol: Option<&str>,
    ) -> impl Iterator<Item = &super::ContributedModel> {
        self.contributed_models().iter().filter(move |model| {
            &model.provider == provider
                && protocol.is_none_or(|protocol| model.protocol == protocol)
                && self.contributed_model_allowed(model, scope)
        })
    }

    pub(super) fn model_alias(&self, model: &str) -> Option<&super::ContributedModelAlias> {
        self.extensions.as_ref()?.model_alias(model)
    }

    #[must_use]
    pub fn responses_max_decompressed_body_bytes(&self) -> usize {
        self.settings.responses_max_decompressed_body_bytes.get()
    }

    #[must_use]
    pub fn client_queue_policy(&self) -> ConcurrencyQueuePolicy {
        self.settings.client_queue_policy
    }

    /// 校验 Provider、实时模型目录和 Client API Key，并构建快照
    pub fn new(
        revision: ConfigRevision,
        values: SettingsValues,
        providers: Vec<ProviderKind>,
        provider_models: Vec<ProviderModel>,
        client_policies: Vec<ClientPolicy>,
    ) -> Result<Self, RoutingError> {
        Self::new_with_privacy_compiler(
            revision,
            values,
            providers,
            provider_models,
            client_policies,
            None,
        )
    }

    pub fn new_with_privacy_compiler(
        revision: ConfigRevision,
        values: SettingsValues,
        providers: Vec<ProviderKind>,
        provider_models: Vec<ProviderModel>,
        client_policies: Vec<ClientPolicy>,
        privacy_compiler: Option<Arc<dyn crate::settings::privacy::PrivacyPolicyCompiler>>,
    ) -> Result<Self, RoutingError> {
        Self::build(
            revision,
            values,
            providers,
            provider_models,
            client_policies,
            privacy_compiler,
            None,
        )
    }

    fn build(
        revision: ConfigRevision,
        values: SettingsValues,
        providers: Vec<ProviderKind>,
        provider_models: Vec<ProviderModel>,
        client_policies: Vec<ClientPolicy>,
        privacy_compiler: Option<Arc<dyn crate::settings::privacy::PrivacyPolicyCompiler>>,
        previous: Option<&Self>,
    ) -> Result<Self, RoutingError> {
        let mut origins = BTreeMap::new();
        for provider in providers {
            if provider.is_plugin() {
                return Err(RoutingError::InvalidIdentifier);
            }
            if origins
                .insert(provider.clone(), ProviderOrigin::Builtin)
                .is_some()
            {
                return Err(RoutingError::DuplicateEntity {
                    entity: "provider",
                    id: provider.to_string(),
                });
            }
        }

        let mut exhaustive_provider_catalogs = BTreeSet::new();
        let mut model_map =
            BTreeMap::<ProviderKind, BTreeMap<UpstreamModelId, ModelCapabilities>>::new();
        let mut presentation_map =
            BTreeMap::<ProviderKind, BTreeMap<UpstreamModelId, super::ModelPresentation>>::new();
        for model in provider_models {
            let ProviderModel {
                provider,
                upstream_model,
                capabilities,
                presentation,
            } = model;
            exhaustive_provider_catalogs.insert(provider.clone());
            if !origins.contains_key(&provider) {
                return Err(RoutingError::NotFound {
                    entity: "provider",
                    id: provider.to_string(),
                });
            }
            let models = model_map.entry(provider.clone()).or_default();
            if models
                .insert(upstream_model.clone(), capabilities)
                .is_some()
            {
                return Err(RoutingError::DuplicateEntity {
                    entity: "provider model",
                    id: upstream_model.to_string(),
                });
            }
            if let Some(presentation) = presentation {
                presentation_map
                    .entry(provider)
                    .or_default()
                    .insert(upstream_model, presentation);
            }
        }

        let mut client_policy_map = BTreeMap::new();
        for policy in client_policies {
            let id = policy.key_id().clone();
            if client_policy_map.insert(id.clone(), policy).is_some() {
                return Err(RoutingError::DuplicateEntity {
                    entity: "client API key",
                    id: id.to_string(),
                });
            }
        }
        client_policy_map.retain(|_, policy| policy.enabled());

        let previous =
            previous.filter(|prior| match (&prior.privacy_compiler, &privacy_compiler) {
                (Some(prior), Some(current)) => Arc::ptr_eq(prior, current),
                (None, None) => true,
                _ => false,
            });
        let settings = CompiledSettings::new(
            values,
            privacy_compiler.as_deref(),
            previous.map(|prior| prior.settings.as_ref()),
        )
        .map_err(|_| RoutingError::InvalidSettings)?;
        Ok(Self {
            settings: Arc::new(settings),
            privacy_compiler,
            unavailable_models: Arc::default(),
            extensions: None,
            revision,
            providers: Arc::new(origins),
            provider_models: Arc::new(model_map),
            provider_model_presentations: Arc::new(presentation_map),
            provider_catalog_generations: Arc::new(BTreeMap::new()),
            exhaustive_provider_catalogs: Arc::new(exhaustive_provider_catalogs),
            model_catalog_accounts: Arc::default(),
            account_directory: Arc::new(RuntimeAccountDirectory::default()),
            client_policies: Arc::new(client_policy_map),
        })
    }

    #[must_use]
    pub fn with_account_directory(mut self, directory: Arc<RuntimeAccountDirectory>) -> Self {
        self.account_directory = directory;
        self
    }

    #[must_use]
    fn with_exhaustive_provider_catalogs(mut self, providers: BTreeSet<ProviderKind>) -> Self {
        self.exhaustive_provider_catalogs = Arc::new(providers);
        self
    }

    fn with_model_catalog_accounts(mut self, accounts: ModelCatalogAccounts) -> Self {
        self.model_catalog_accounts = Arc::new(accounts);
        self
    }

    #[must_use]
    pub fn account_schedule_duty(
        &self,
        id: &ProviderAccountId,
        now: std::time::SystemTime,
        shift_usage: Option<crate::account::duty::ShiftUsage>,
    ) -> Option<crate::account::duty::ScheduleDuty> {
        self.account_directory.schedules.duty(
            id,
            self.account_directory.account(id)?,
            now,
            shift_usage,
        )
    }

    #[must_use]
    pub fn all_account_scope(&self) -> Arc<FrozenAccountScope> {
        Arc::new(FrozenAccountScope::new(
            Arc::clone(&self.account_directory),
            ClientRoutingScope::all_accounts(),
        ))
    }

    #[must_use]
    fn with_provider_catalog_generations(
        mut self,
        generations: BTreeMap<ProviderKind, ProviderCatalogGeneration>,
    ) -> Self {
        self.provider_catalog_generations = Arc::new(generations);
        self
    }

    #[must_use]
    pub fn provider_catalog_generations(
        &self,
    ) -> &BTreeMap<ProviderKind, ProviderCatalogGeneration> {
        &self.provider_catalog_generations
    }

    #[must_use]
    pub const fn revision(&self) -> ConfigRevision {
        self.revision
    }

    /// 返回目录发现模型与设置映射的并集，仅用于公开模型展示
    #[must_use]
    pub fn public_models_for_provider(&self, provider: &ProviderKind) -> Vec<PublicModelId> {
        let Some(registration) = self.registry().get(provider) else {
            return Vec::new();
        };
        let mut models = BTreeSet::new();
        if let Some(discovered) = self.provider_models.get(provider) {
            models.extend(
                discovered
                    .keys()
                    .filter_map(|model| PublicModelId::new(model.as_str().to_owned()).ok()),
            );
        }
        models.extend(
            self.settings
                .values
                .model_mappings
                .keys()
                .filter_map(|model| PublicModelId::new(model.clone()).ok()),
        );
        models.extend(
            self.contributed_models()
                .iter()
                .filter(|model| &model.provider == provider)
                .map(|model| model.id.clone()),
        );
        if let Some(extensions) = &self.extensions {
            for alias in extensions.effective_model_aliases() {
                if &alias.provider == provider {
                    models.insert(alias.id.clone());
                } else {
                    models.remove(&alias.id);
                }
            }
        }
        models.retain(|model| {
            self.model_target(model.as_str())
                .is_some_and(|target| registration.owns(model, &target))
        });
        models.into_iter().collect()
    }

    /// 返回 Provider 已明确声明画像的公开模型；没有画像时不猜测 Provider 语义
    #[must_use]
    pub fn public_model_profiles_for_provider(
        &self,
        provider: &ProviderKind,
    ) -> Vec<super::PublicModelProfile> {
        if matches!(
            self.registry().origin(provider),
            Some(ProviderOrigin::Plugin { .. })
        ) {
            return self.plugin_profiles(provider, None, None);
        }
        let Some(presentations) = self.provider_model_presentations.get(provider) else {
            return Vec::new();
        };
        self.public_models_for_provider(provider)
            .into_iter()
            .filter_map(|model| {
                let target = self.mapped_model(model.as_str());
                let presentation = presentations.get(target.as_str())?;
                Some(super::PublicModelProfile::new(model, presentation.clone()))
            })
            .collect()
    }

    #[must_use]
    pub fn public_models(&self) -> Vec<PublicModelId> {
        self.registry()
            .iter()
            .flat_map(|entry| self.public_models_for_provider(entry.id))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// 分组编辑器使用成员账号的实际模型，可编辑已停用或已限制模型的分组
    #[must_use]
    pub fn upstream_models_for_group(&self, group: &AccountGroupId) -> Vec<UpstreamModelId> {
        let mut models = BTreeSet::new();
        for (account_id, account) in self.account_directory.accounts_in_group(group) {
            let provider = account.provider_kind();
            if self.registry().get(provider).is_none() {
                continue;
            }
            let access = account.model_access();
            if access.mode() == crate::account::AccountModelAccessMode::Allowlist {
                // 原生图片、Search 和透传模型可能只有账号白名单明确声明了 ID
                models.extend(
                    access
                        .models()
                        .iter()
                        .filter_map(|id| UpstreamModelId::new(id.clone()).ok()),
                );
            }
            let sources = self.model_catalog_accounts.get(provider);
            if let Some(catalog) = self.provider_models.get(provider) {
                models.extend(
                    catalog
                        .keys()
                        .filter(|model| {
                            access.allows(model.as_str())
                                && sources
                                    .and_then(|sources| sources.get(model.as_str()))
                                    .is_none_or(|sources| sources.contains(account_id))
                        })
                        .cloned(),
                );
            }
            for contribution in self.contributed_models() {
                if &contribution.provider == provider && contribution.accounts.contains(account_id)
                {
                    let target = self.mapped_model(contribution.id.as_str());
                    if access.allows(&target)
                        && let Ok(model) = UpstreamModelId::new(target)
                    {
                        models.insert(model);
                    }
                }
            }
        }
        models.into_iter().collect()
    }

    /// 合并冻结账号范围内实际存在 Provider 的公开模型
    #[must_use]
    pub fn public_models_for_scope(&self, scope: &FrozenAccountScope) -> Vec<PublicModelId> {
        scope
            .provider_kinds()
            .iter()
            .flat_map(|provider| {
                self.public_models_for_provider(provider)
                    .into_iter()
                    .filter(|model| self.catalog_model_allowed_for_scope(provider, model, scope))
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// 协议目录复用执行路由的能力与范围判断，不公布当前入口无法调用的模型
    #[must_use]
    pub fn public_models_for_operation(
        &self,
        scope: &Arc<FrozenAccountScope>,
        operation: &Operation,
    ) -> Vec<PublicModelId> {
        let requirements = operation.capability_requirements();
        self.public_models_for_scope(scope)
            .into_iter()
            .filter(|model| {
                if self
                    .plan(
                        model,
                        operation,
                        Arc::clone(scope),
                        &RoutingContext::default(),
                    )
                    .is_ok()
                {
                    return true;
                }
                // 目录查询没有指定档位，只需一个获准的成员账号支持该操作
                let target = self.mapped_model(model.as_str());
                scope.provider_kinds().iter().any(|provider| {
                    let Some(group) = self.model_group(provider, &target) else {
                        return false;
                    };
                    if !self.contains_public_model_for_provider(model, provider)
                        || group.match_operation(operation, &requirements).is_none()
                    {
                        return false;
                    }
                    group.reasoning_variants.values().any(|variant| {
                        let Some(member) = self
                            .provider_models
                            .get(provider)
                            .and_then(|models| models.get(&variant.model))
                        else {
                            return false;
                        };
                        let accounts = member.operation_accounts(operation.kind());
                        member.match_operation(operation, &requirements).is_some()
                            && Self::authorized_source_accounts(
                                provider,
                                variant.model.as_str(),
                                &variant.accounts,
                                scope,
                            )
                            .any(|account| accounts.is_none_or(|allowed| allowed.contains(account)))
                    })
                })
            })
            .collect()
    }

    /// 复用执行计划筛选目录来源，保留元数据供客户端投影，不按展示状态裁剪模型
    #[must_use]
    pub fn model_metadata_for_operation(
        &self,
        scope: &Arc<FrozenAccountScope>,
        operation: &Operation,
    ) -> Vec<super::ExecutableModelMetadata<'_>> {
        let mut entries = Vec::new();
        for model in self.public_models_for_scope(scope) {
            let Ok(plan) = self.plan(
                &model,
                operation,
                Arc::clone(scope),
                &RoutingContext::default(),
            ) else {
                continue;
            };
            let mut sources = Vec::new();
            for candidate in plan.candidates() {
                // 独立平台的真实型号由本代静态目录保留，能力和账号已经过执行计划核实
                if matches!(
                    self.registry().origin(candidate.provider()),
                    Some(ProviderOrigin::Plugin { .. })
                ) {
                    if let Some(platform) = self.extensions.as_ref().and_then(|set| {
                        set.qualified_model(configured_model(model.as_str(), self.settings())?)
                    }) {
                        sources.push(super::ModelMetadataSource {
                            target: platform.target,
                            metadata: None,
                        });
                    }
                    continue;
                }
                let Some((target, capabilities)) = candidate.upstream_model().and_then(|target| {
                    self.provider_models
                        .get(candidate.provider())?
                        .get_key_value(target)
                }) else {
                    continue;
                };
                if capabilities.account_metadata.is_empty() {
                    sources.push(super::ModelMetadataSource {
                        target,
                        metadata: None,
                    });
                } else {
                    sources.extend(capabilities.account_metadata.iter().filter_map(
                        |(account, metadata)| {
                            candidate
                                .account_scope()
                                .allows_model(account, target.as_str())
                                .then_some(super::ModelMetadataSource {
                                    target,
                                    metadata: Some(metadata),
                                })
                        },
                    ));
                }
            }
            if !sources.is_empty() {
                entries.push(super::ExecutableModelMetadata { model, sources });
            }
        }
        entries
    }

    /// 合并冻结账号范围内实际存在 Provider 的公开模型画像
    #[must_use]
    pub fn public_model_profiles_for_scope(
        &self,
        scope: &FrozenAccountScope,
    ) -> Vec<super::PublicModelProfile> {
        let mut profiles = BTreeMap::new();
        for provider in scope.provider_kinds() {
            for profile in self.profiles_for_provider_scope(provider, scope, None) {
                profiles
                    .entry(profile.model().clone())
                    .or_insert_with(|| profile.presentation().clone());
            }
        }
        profiles
            .into_iter()
            .map(|(model, presentation)| super::PublicModelProfile::new(model, presentation))
            .collect()
    }

    pub(crate) fn profiles_for_provider_scope(
        &self,
        provider: &ProviderKind,
        scope: &FrozenAccountScope,
        filter: Option<ModelCatalogFilter<'_>>,
    ) -> Vec<super::PublicModelProfile> {
        if matches!(
            self.registry().origin(provider),
            Some(ProviderOrigin::Plugin { .. })
        ) {
            return self.plugin_profiles(provider, Some(scope), filter);
        }
        let protocol = filter.map(ModelCatalogFilter::protocol);
        let mut profiles = self.public_model_profiles_for_provider(provider);
        profiles.retain(|profile| {
            self.native_catalog_model_allowed_for_scope(provider, profile.model(), scope)
                && protocol.is_none_or(|protocol| {
                    let target = self.mapped_model(profile.model().as_str());
                    self.provider_models
                        .get(provider)
                        .and_then(|models| models.get(target.as_str()))
                        .is_some_and(|model| {
                            model.supports_generation_protocol(protocol)
                                && model
                                    .operation_accounts(OperationKind::Generate)
                                    .is_none_or(|accounts| {
                                        accounts
                                            .iter()
                                            .any(|account| scope.allows_model(account, &target))
                                    })
                        })
                })
        });
        // Provider 画像按公开 ID 排序，追加的插件画像保留注册顺序，不参与二分查找
        let provider_count = profiles.len();
        for model in self.contributed_models_for_scope(provider, scope, protocol) {
            match profiles[..provider_count]
                .binary_search_by(|profile| profile.model().cmp(&model.id))
            {
                Ok(index) => profiles[index].presentation.clone_from(&model.presentation),
                Err(_) => profiles.push(model.public_profile()),
            }
        }
        // 别名及适配器画像也按路由选中的分组成员裁剪，默认档位必须能在当前范围执行
        profiles.retain_mut(|profile| {
            let Some(group) =
                self.model_group(provider, &self.mapped_model(profile.model.as_str()))
            else {
                return true;
            };
            let presentation = &mut profile.presentation;
            presentation.supported_reasoning_efforts.retain(|effort| {
                group
                    .reasoning_variants
                    .get(effort)
                    .is_some_and(|variant| self.variant_allowed(provider, variant, scope))
            });
            let efforts = &presentation.supported_reasoning_efforts;
            if !presentation
                .default_reasoning_effort
                .as_ref()
                .is_some_and(|default| efforts.contains(default))
            {
                presentation.default_reasoning_effort = efforts.first().cloned();
            }
            !efforts.is_empty()
        });
        profiles
    }

    fn plugin_profiles(
        &self,
        provider: &ProviderKind,
        scope: Option<&FrozenAccountScope>,
        filter: Option<ModelCatalogFilter<'_>>,
    ) -> Vec<super::PublicModelProfile> {
        let protocol = filter.map(ModelCatalogFilter::protocol);
        let generation_catalog = matches!(filter, Some(ModelCatalogFilter::Generation(_)));
        self.public_models_for_provider(provider)
            .into_iter()
            .filter_map(|id| {
                let ModelTarget::Plugin(model) = self.model_target(id.as_str())? else {
                    return None;
                };
                let source = model.sources().find(|source| {
                    protocol.is_none_or(|protocol| source.protocol == protocol)
                        && (!generation_catalog
                            || source
                                .capabilities
                                .supports_generation_protocol(&source.protocol))
                        && scope.is_none_or(|scope| self.contributed_model_allowed(source, scope))
                })?;
                let presentation = source.presentation.clone();
                Some(super::PublicModelProfile::new(id, presentation))
            })
            .collect()
    }

    /// 已知模型只属于明确声明它的 Provider；未知模型仍可由非完整目录透传
    #[must_use]
    pub fn contains_public_model_for_provider(
        &self,
        public_model: &PublicModelId,
        provider: &ProviderKind,
    ) -> bool {
        let Some(registration) = self.registry().get(provider) else {
            return false;
        };
        let Some(target) = self.model_target(public_model.as_str()) else {
            return false;
        };
        if !registration.owns(public_model, &target) {
            return false;
        }
        let ModelTarget::Builtin(upstream) = target else {
            return true;
        };
        let Ok(upstream_model) = UpstreamModelId::from_client_wire(upstream) else {
            return false;
        };
        self.provider_models
            .get(provider)
            .is_some_and(|models| models.contains_key(&upstream_model))
            || self
                .contributed_models()
                .iter()
                .any(|model| &model.provider == provider && &model.id == public_model)
            || (!self.exhaustive_provider_catalogs.contains(provider)
                && !self.is_known_model(public_model, &upstream_model))
    }

    /// 通用模型候选资格，不以原生目录来源限制推理，也不替代操作能力与实时选号检查
    #[must_use]
    pub fn allows_public_model_for_account(
        &self,
        public_model: &PublicModelId,
        scope: &FrozenAccountScope,
        account: &ProviderAccountId,
    ) -> bool {
        let Some(provider) = scope.account_provider(account) else {
            return false;
        };
        let Some(target) = self.model_target(public_model.as_str()) else {
            return false;
        };
        if !self
            .registry()
            .get(provider)
            .is_some_and(|entry| entry.owns(public_model, &target))
        {
            return false;
        }
        if let ModelTarget::Plugin(model) = target {
            return scope.allows_model(account, model.target.as_str())
                && model
                    .sources()
                    .any(|source| source.accounts.contains(account));
        }
        let upstream = target.upstream();
        if let Some(group) = self.model_group(provider, upstream) {
            return self.contains_public_model_for_provider(public_model, provider)
                && group.reasoning_variants.values().any(|variant| {
                    variant.accounts.contains(account)
                        && scope.allows_model(account, variant.model.as_str())
                });
        }
        if !scope.allows_model(account, upstream)
            || !self.contains_public_model_for_provider(public_model, provider)
        {
            return false;
        }
        let Ok(upstream) = UpstreamModelId::from_client_wire(upstream) else {
            return false;
        };
        let native = self
            .provider_models
            .get(provider)
            .is_some_and(|models| models.contains_key(&upstream));
        // 仅由适配器贡献的模型仍受声明账号范围限制，不能借发现型目录扩大资格
        native
            || !self
                .contributed_models()
                .iter()
                .any(|model| &model.provider == provider && &model.id == public_model)
            || self.contributed_models().iter().any(|model| {
                &model.provider == provider
                    && &model.id == public_model
                    && model.accounts.contains(account)
            })
    }

    fn is_known_model(
        &self,
        public_model: &PublicModelId,
        upstream_model: &UpstreamModelId,
    ) -> bool {
        self.provider_models
            .values()
            .any(|models| models.contains_key(upstream_model))
            || self.contributed_models().iter().any(|model| {
                &model.id == public_model || model.id.as_str() == upstream_model.as_str()
            })
    }

    #[must_use]
    pub fn contains_public_model_for_scope(
        &self,
        public_model: &PublicModelId,
        scope: &FrozenAccountScope,
    ) -> bool {
        scope.provider_kinds().iter().any(|provider| {
            self.contains_public_model_for_provider(public_model, provider)
                && self.catalog_model_allowed_for_scope(provider, public_model, scope)
        })
    }

    pub(crate) fn catalog_model_allowed_for_scope(
        &self,
        provider: &ProviderKind,
        public_model: &PublicModelId,
        scope: &FrozenAccountScope,
    ) -> bool {
        let Some(target) = self.model_target(public_model.as_str()) else {
            return false;
        };
        if !self
            .registry()
            .get(provider)
            .is_some_and(|entry| entry.owns(public_model, &target))
        {
            return false;
        }
        if let ModelTarget::Plugin(model) = target {
            return model.sources().any(|source| {
                Self::authorized_source_accounts(
                    provider,
                    model.target.as_str(),
                    &source.accounts,
                    scope,
                )
                .next()
                .is_some()
            });
        }
        self.native_catalog_model_allowed_for_scope(provider, public_model, scope)
            || self.contributed_models().iter().any(|model| {
                &model.provider == provider
                    && &model.id == public_model
                    && self.contributed_model_allowed(model, scope)
            })
    }

    pub(crate) fn supports_native_feature(
        &self,
        provider: &ProviderKind,
        model: &UpstreamModelId,
        feature: crate::operation::Feature,
    ) -> bool {
        self.provider_models
            .get(provider)
            .and_then(|models| models.get(model))
            .and_then(|capabilities| capabilities.features.get(&feature))
            == Some(&super::SupportLevel::Native)
    }

    fn model_group(&self, provider: &ProviderKind, model: &str) -> Option<&ModelCapabilities> {
        self.provider_models
            .get(provider)?
            .get(model)
            .filter(|capabilities| !capabilities.reasoning_variants.is_empty())
    }

    fn variant_allowed(
        &self,
        provider: &ProviderKind,
        variant: &super::ReasoningModelVariant,
        scope: &FrozenAccountScope,
    ) -> bool {
        Self::authorized_source_accounts(provider, variant.model.as_str(), &variant.accounts, scope)
            .next()
            .is_some()
    }

    // 只核对声明来源的账号归属和目标型号授权，操作能力由目录或执行入口另行判断
    pub(super) fn authorized_source_accounts<'a>(
        provider: &'a ProviderKind,
        target: &'a str,
        accounts: &'a BTreeSet<ProviderAccountId>,
        scope: &'a FrozenAccountScope,
    ) -> impl Iterator<Item = &'a ProviderAccountId> {
        accounts.iter().filter(move |account| {
            scope.account_provider(account) == Some(provider) && scope.allows_model(account, target)
        })
    }

    fn native_catalog_model_allowed_for_scope(
        &self,
        provider: &ProviderKind,
        public_model: &PublicModelId,
        scope: &FrozenAccountScope,
    ) -> bool {
        let upstream_model = self.mapped_model(public_model.as_str());
        if let Some(group) = self.model_group(provider, &upstream_model) {
            return group
                .reasoning_variants
                .values()
                .any(|variant| self.variant_allowed(provider, variant, scope));
        }
        match self
            .model_catalog_accounts
            .get(provider)
            .and_then(|models| models.get(&upstream_model))
        {
            Some(accounts) => {
                Self::authorized_source_accounts(provider, &upstream_model, accounts, scope)
                    .next()
                    .is_some()
            }
            None => {
                // 只有插件声明的模型不能借非完整原生目录扩大到其他账号
                let native = self.provider_models.get(provider).is_some_and(|models| {
                    models.keys().any(|model| model.as_str() == upstream_model)
                });
                let contributed = self
                    .contributed_models()
                    .iter()
                    .any(|model| &model.provider == provider && &model.id == public_model);
                (native || !contributed) && scope.allows_provider_model(provider, &upstream_model)
            }
        }
    }

    #[must_use]
    pub fn mapped_model(&self, requested: &str) -> String {
        self.model_target(requested)
            .map_or(requested, |target| target.upstream())
            .to_owned()
    }

    /// 路由策略改写前先冻结平台归属，未发布的限定名不能借改写转交其他平台
    pub(crate) fn plugin_target<'a>(
        &'a self,
        public_model: &'a PublicModelId,
    ) -> Result<Option<&'a ProviderKind>, RoutingError> {
        match self.request_target(public_model)? {
            ModelTarget::Plugin(model) => Ok(Some(model.provider)),
            ModelTarget::Builtin(_) => Ok(None),
        }
    }

    fn request_target<'a>(
        &'a self,
        public_model: &'a PublicModelId,
    ) -> Result<ModelTarget<'a>, RoutingError> {
        self.model_target(public_model.as_str())
            .ok_or_else(|| RoutingError::NoCapableProvider {
                model: public_model.as_str().to_owned(),
            })
    }

    pub(super) fn qualified_model<'a>(
        &'a self,
        requested: &'a str,
    ) -> Option<super::extensions::QualifiedModel<'a>> {
        match self.model_target(requested)? {
            ModelTarget::Plugin(platform) => Some(platform),
            ModelTarget::Builtin(_) => None,
        }
    }

    // 先解析当前请求的映射，再按限定名绑定平台，实际型号不参与第二轮全局查找
    pub(super) fn model_target<'a>(&'a self, requested: &'a str) -> Option<ModelTarget<'a>> {
        if self.unavailable_models.contains_key(requested) {
            return None;
        }
        let current = configured_model(requested, self.settings())?;
        if PublicModelId::qualified(current) {
            // 插件短名不得抢占内置目录、适配器模型或既有扩展别名
            if self.model_alias(requested).is_some()
                || self.unavailable_models.contains_key(current)
                || self
                    .provider_models
                    .values()
                    .any(|models| models.contains_key(requested))
                || (requested != current
                    && self
                        .contributed_models()
                        .iter()
                        .any(|model| model.id.as_str() == requested))
            {
                return None;
            }
            // 限定名与注册表共用同一代已校验的平台索引
            return self
                .extensions
                .as_ref()?
                .qualified_model(current)
                .map(ModelTarget::Plugin);
        }
        if let Some(alias) = self.model_alias(requested) {
            return (!alias.provider.is_plugin()
                && !PublicModelId::qualified(alias.target.as_str()))
            .then_some(ModelTarget::Builtin(alias.target.as_str()));
        }
        Some(ModelTarget::Builtin(current))
    }

    pub fn client_policies(&self) -> impl Iterator<Item = &ClientPolicy> {
        self.client_policies.values()
    }

    #[must_use]
    pub fn client_policy(&self, id: &ClientApiKeyId) -> Option<&ClientPolicy> {
        self.client_policies.get(id)
    }

    /// 返回当前 Key 范围、本代次注册表与请求路由限制共同允许的 Provider
    #[must_use]
    pub fn available_providers(
        &self,
        account_scope: &FrozenAccountScope,
        context: &RoutingContext,
    ) -> BTreeSet<ProviderKind> {
        self.available_provider_kinds(account_scope, context)
            .cloned()
            .collect()
    }

    pub(crate) fn available_provider_kinds<'a>(
        &'a self,
        account_scope: &'a FrozenAccountScope,
        context: &'a RoutingContext,
    ) -> impl Iterator<Item = &'a ProviderKind> {
        account_scope
            .provider_kinds()
            .iter()
            .filter(|provider| self.available_registration(provider, context).is_some())
    }

    fn available_registration(
        &self,
        provider: &ProviderKind,
        context: &RoutingContext,
    ) -> Option<super::ProviderRegistration<'_>> {
        if context
            .required_provider
            .as_ref()
            .is_some_and(|required| required != provider)
            || context.blocked_providers.contains(provider)
        {
            return None;
        }
        self.registry().get(provider)
    }

    #[must_use]
    pub fn min_codex_client_versions(&self) -> &CodexClientMinVersions {
        &self.settings.min_codex_client_versions
    }

    pub fn plan(
        &self,
        public_model: &PublicModelId,
        operation: &Operation,
        account_scope: Arc<FrozenAccountScope>,
        context: &RoutingContext,
    ) -> Result<RoutingPlan, RoutingError> {
        self.plan_inner(public_model, operation, account_scope, context, true, None)
    }

    /// 按实际目标分别校验目录、分组和账号。选中直连或常规路径后，重试沿用同一份计划。
    pub fn plan_with_direct_account_model(
        &self,
        public_model: &PublicModelId,
        operation: &Operation,
        scope: Arc<FrozenAccountScope>,
        context: &RoutingContext,
        direct: DirectAccountModel<'_>,
        uses_native_upstream: impl Fn(&ProviderAccountId) -> bool,
    ) -> Result<RoutingPlan, RoutingError> {
        let DirectAccountModel {
            provider,
            model: target,
            continuation_owner,
        } = direct;
        if provider.is_plugin()
            || !matches!(
                self.model_target(target.as_str()),
                Some(ModelTarget::Builtin(_))
            )
            || public_model.is_plugin_qualified()
            || self.model_alias(public_model.as_str()).is_some()
            || self
                .settings
                .values
                .model_mappings
                .contains_key(public_model.as_str())
        {
            return self.plan(public_model, operation, scope, context);
        }
        // 自动替换必须有原生目录依据；未替换的账号仍使用普通请求的路由合同。
        let sources = self
            .model_catalog_accounts
            .get(provider)
            .and_then(|models| models.get(target.as_str()));
        let direct_accounts = scope
            .allowed_account_ids()
            .filter(|id| {
                scope.directory().account(id).is_some_and(|account| {
                    account.provider_kind() == provider && account.is_direct_account()
                }) && scope.allows_model(id, target.as_str())
                    && sources.is_none_or(|accounts| accounts.contains(*id))
                    && uses_native_upstream(id)
            })
            .cloned()
            .collect::<BTreeSet<_>>();
        // 原生续接先用原账号，容量恢复仍可在同模型的授权账号间换号
        if !direct_accounts.is_empty()
            && continuation_owner.is_none_or(|owner| direct_accounts.contains(owner))
            && let Ok(plan) = self.plan_inner(
                public_model,
                operation,
                Arc::new(
                    scope.restricted_to(&BTreeSet::from([provider.clone()]), &direct_accounts),
                ),
                context,
                true,
                Some(target),
            )
        {
            return Ok(plan);
        }
        // 只有尚未开始任何 attempt 的请求才可保留原模型；两个模型从不进入同一重试计划。
        self.plan(public_model, operation, scope, context)
    }

    /// 管理探测已固定目标账号，不使用数据面 Key 的账号模型政策裁决探测资格
    pub(crate) fn plan_diagnostic(
        &self,
        public_model: &PublicModelId,
        operation: &Operation,
        context: &RoutingContext,
    ) -> Result<RoutingPlan, RoutingError> {
        // 探测没有 Client Key，沿用同一发布快照的全局画像
        let scope = self
            .all_account_scope()
            .as_ref()
            .clone()
            .with_request_profiles(self.settings().request_profiles().clone());
        self.plan_inner(
            public_model,
            operation,
            Arc::new(scope),
            context,
            false,
            None,
        )
    }

    fn plan_inner(
        &self,
        public_model: &PublicModelId,
        operation: &Operation,
        account_scope: Arc<FrozenAccountScope>,
        context: &RoutingContext,
        enforce_routing_policy: bool,
        direct_model: Option<&UpstreamModelId>,
    ) -> Result<RoutingPlan, RoutingError> {
        // 注册请求只能由端点路由核对模板、操作和代次，不得转成模型透传
        if let Operation::ProviderHttp(request) = operation
            && let Some(matched) = request.matched_endpoint()
        {
            return Err(RoutingError::NoCapableProviderEndpoint {
                provider: matched.provider.as_str().to_owned(),
            });
        }
        let requirements = operation.capability_requirements();
        let mut candidates = Vec::new();

        if context.required_provider.is_none() && account_scope.provider_kinds().is_empty() {
            return Err(RoutingError::EmptyAccountScope);
        }

        let requested_model = public_model.as_str();
        let destination = self.request_target(public_model)?;
        let explicitly_mapped = self
            .settings
            .values
            .model_mappings
            .contains_key(requested_model)
            || self.model_alias(requested_model).is_some()
            || public_model.is_plugin_qualified();
        let upstream_model = if let Some(direct) = direct_model {
            direct.clone()
        } else {
            let mapped_model = destination.upstream();
            if explicitly_mapped {
                UpstreamModelId::new(mapped_model)
            } else {
                UpstreamModelId::from_client_wire(mapped_model)
            }
            .map_err(|_| RoutingError::InvalidIdentifier)?
        };
        if !explicitly_mapped
            && enforce_routing_policy
            && direct_model.is_none()
            && operation.is_native_web_search()
            && let Some(search) = self.native_web_search_candidates(
                &upstream_model,
                operation.protocol(),
                &account_scope,
                context,
                requirements.requested_output_tokens(),
            )
        {
            return Ok(self.model_plan(operation, account_scope, search?));
        }
        let grouped = self.registry().iter().any(|registration| {
            registration.owns(public_model, &destination)
                && self
                    .model_group(registration.id, upstream_model.as_str())
                    .is_some()
        });
        if !grouped
            && enforce_routing_policy
            && account_scope.groups_deny_model(Some(upstream_model.as_str()))
        {
            return Err(RoutingError::GroupModelDenied);
        }
        // 归属先于账号范围、能力与路由约束判定，原 Provider 被排除不能变成跨平台透传
        let known_model = matches!(destination, ModelTarget::Plugin(_))
            || self.is_known_model(public_model, &upstream_model);

        let providers = context.required_provider.as_ref().map_or_else(
            || account_scope.provider_kinds().clone(),
            |provider| BTreeSet::from([provider.clone()]),
        );
        let search = operation.requires_web_search();
        let mut invalid_variant = false;
        let mut group_model_denied = false;
        let mut search_unavailable = false;
        for provider in &providers {
            let Some(registration) = self.available_registration(provider, context) else {
                continue;
            };
            if !registration.owns(public_model, &destination) {
                continue;
            }
            let group = self.model_group(provider, upstream_model.as_str());
            let group_search_targets = group
                .and_then(|group| group.dedicated_web_search.as_deref())
                .filter(|_| operation.is_native_web_search());
            let mut search_variants = None;
            let source = if let Some(group) = group {
                if group.match_operation(operation, &requirements).is_none() {
                    continue;
                }
                if group_search_targets.is_some() {
                    // 独立搜索只执行搜索型号，任一获准的具体成员都能证明同账号的分组资格
                    search_variants = Some(group.reasoning_variants.values());
                    None
                } else {
                    let effort = operation.requested_reasoning_effort();
                    let Some(variant) = effort
                        .as_ref()
                        .and_then(|level| group.reasoning_variants.get(level))
                    else {
                        invalid_variant = true;
                        continue;
                    };
                    Some((&variant.model, Some(&variant.accounts)))
                }
            } else {
                Some((&upstream_model, None))
            };
            let sources = source.into_iter().chain(
                search_variants
                    .into_iter()
                    .flatten()
                    .map(|variant| (&variant.model, Some(&variant.accounts))),
            );
            let mut targets = BTreeMap::<_, BTreeSet<_>>::new();
            for (upstream_model, accounts) in sources {
                if accounts.is_some_and(BTreeSet::is_empty) {
                    continue;
                }
                let mut candidate_scope = accounts.map_or_else(
                    || Arc::clone(&account_scope),
                    |accounts| {
                        Arc::new(
                            account_scope
                                .restricted_to(&BTreeSet::from([provider.clone()]), accounts),
                        )
                    },
                );
                if enforce_routing_policy
                    && candidate_scope.groups_deny_model(Some(upstream_model.as_str()))
                {
                    group_model_denied = true;
                    continue;
                }
                // 强制 Provider 路由也不能扩大 Key 授权；管理诊断的目标账号由探测入口固定
                if enforce_routing_policy
                    && !candidate_scope.allows_provider_model(provider, upstream_model.as_str())
                {
                    continue;
                }
                let capabilities = registration.native(upstream_model.as_str());
                // 内置平台的原生协议以目录为准，独立平台用本代模型贡献声明的协议
                if operation.requires_native_protocol()
                    && matches!(registration.origin, ProviderOrigin::Builtin)
                    && !capabilities.is_some_and(|model| {
                        model
                            .native_generation_protocols
                            .contains(operation.protocol())
                    })
                {
                    continue;
                }
                // 直连模型需要原生能力，不能借用插件为同名模型声明的账号与能力。
                let contributions = if direct_model.is_some() {
                    if capabilities.is_none() {
                        continue;
                    }
                    Vec::new()
                } else {
                    registration.contributions(public_model, &destination)
                };
                if enforce_routing_policy
                    && let Some(native_accounts) =
                        capabilities.and_then(|model| model.operation_accounts(operation.kind()))
                {
                    // 适配器独立声明账号与能力，随后与原生候选分别匹配
                    let mut accounts = std::borrow::Cow::Borrowed(native_accounts);
                    if !contributions.is_empty() {
                        accounts.to_mut().extend(
                            contributions
                                .iter()
                                .flat_map(|model| model.accounts.iter().cloned()),
                        );
                    }
                    let narrowed = candidate_scope.restricted_to(&Default::default(), &accounts);
                    if !narrowed.allows_provider_model(provider, upstream_model.as_str()) {
                        continue;
                    }
                    candidate_scope = Arc::new(narrowed);
                }
                let emulated_features = if contributions.is_empty() {
                    match capabilities {
                        Some(capabilities) => {
                            let Some(emulated) =
                                capabilities.match_operation(operation, &requirements)
                            else {
                                continue;
                            };
                            emulated
                        }
                        // 固定账号诊断由指定 Provider 向上游核实，停用账号可能从未出现在公开目录
                        None if enforce_routing_policy
                            && (known_model
                                || self.exhaustive_provider_catalogs.contains(provider)) =>
                        {
                            continue;
                        }
                        None => BTreeSet::new(),
                    }
                } else {
                    let native = capabilities
                        .and_then(|value| value.match_operation(operation, &requirements));
                    let capable_accounts: BTreeSet<_> = contributions
                        .iter()
                        .filter(|model| {
                            if model.protocol != operation.protocol() {
                                return false;
                            }
                            if matches!(registration.origin, ProviderOrigin::Plugin { .. }) {
                                model
                                    .capabilities
                                    .match_requirements(&requirements)
                                    .is_some()
                            } else {
                                model
                                    .capabilities
                                    .match_operation(operation, &requirements)
                                    .is_some()
                            }
                        })
                        .flat_map(|model| {
                            Self::authorized_source_accounts(
                                provider,
                                upstream_model.as_str(),
                                &model.accounts,
                                &candidate_scope,
                            )
                        })
                        .cloned()
                        .collect();
                    if native.is_some() {
                        // 这些账号实际由适配器执行，不能借用同名原生模型的能力
                        let mut restricted = candidate_scope.as_ref().clone();
                        for account in contributions.iter().flat_map(|model| model.accounts.iter())
                        {
                            if !capable_accounts.contains(account) {
                                restricted = restricted.excluding_account(account.clone());
                            }
                        }
                        candidate_scope = Arc::new(restricted);
                    } else {
                        // restricted_to 的空集合表示不收窄，因此必须先拒绝空候选
                        if capable_accounts.is_empty() {
                            continue;
                        }
                        candidate_scope = Arc::new(
                            candidate_scope.restricted_to(&Default::default(), &capable_accounts),
                        );
                    }
                    if !candidate_scope.allows_provider_model(provider, upstream_model.as_str()) {
                        continue;
                    }
                    native.unwrap_or_default()
                };
                // 原生输出上限属于具体型号与账号，适配器账号沿用自己的能力合同
                if let (Some(requested), Some(model)) =
                    (requirements.requested_output_tokens(), capabilities)
                {
                    let mut excluded = model
                        .account_metadata
                        .iter()
                        .filter_map(|(id, metadata)| {
                            (metadata
                                .max_output_tokens
                                .is_some_and(|limit| requested > limit)
                                && !contributions
                                    .iter()
                                    .any(|adapter| adapter.accounts.contains(id))
                                && candidate_scope.allows(id))
                            .then_some(id)
                        })
                        .peekable();
                    if excluded.peek().is_some() {
                        let mut narrowed = candidate_scope.as_ref().clone();
                        narrowed.exclude_accounts(excluded.cloned());
                        if !narrowed.allows_provider_model(provider, upstream_model.as_str()) {
                            continue;
                        }
                        candidate_scope = Arc::new(narrowed);
                    }
                }
                if let Some(model) = capabilities
                    && let Some(search_models) = group_search_targets
                        .or(model.dedicated_web_search.as_deref().filter(|_| search))
                {
                    // 仅目录中同时拥有请求型号和搜索目标的账号可执行本次搜索
                    for account in model.account_metadata.keys() {
                        if !candidate_scope.allows_model(account, upstream_model.as_str()) {
                            continue;
                        }
                        let Some(target) = search_models.get(account) else {
                            search_unavailable = true;
                            continue;
                        };
                        if !candidate_scope.allows_model_pair(
                            account,
                            upstream_model.as_str(),
                            target.as_str(),
                        ) {
                            group_model_denied |=
                                candidate_scope.groups_deny_model(Some(target.as_str()));
                            continue;
                        }
                        if !self.search_target_fits(
                            provider,
                            account,
                            target,
                            requirements.requested_output_tokens(),
                        ) {
                            continue;
                        }
                        targets
                            .entry((target, emulated_features.clone()))
                            .or_default()
                            .insert(account.clone());
                    }
                    continue;
                }
                candidates.push(ProviderCandidate {
                    dedicated_web_search: false,
                    requires_direct_authentication: direct_model.is_some(),
                    provider: provider.clone(),
                    upstream_model: Some(upstream_model.clone()),
                    emulated_features,
                    account_scope: candidate_scope,
                });
            }
            for ((target, emulated_features), accounts) in targets {
                candidates.push(ProviderCandidate {
                    dedicated_web_search: true,
                    requires_direct_authentication: direct_model.is_some(),
                    provider: provider.clone(),
                    upstream_model: Some(target.clone()),
                    emulated_features,
                    account_scope: Arc::new(
                        account_scope.restricted_to(&Default::default(), &accounts),
                    ),
                });
            }
        }

        // 冷启动或目录不可读时不能按 Provider 名称猜测模型归属
        if !known_model && candidates.len() > 1 {
            return Err(RoutingError::NoCapableProvider {
                model: public_model.as_str().to_owned(),
            });
        }

        if candidates.is_empty() {
            if group_model_denied {
                return Err(RoutingError::GroupModelDenied);
            }
            if search_unavailable {
                return Err(RoutingError::WebSearchUnavailable);
            }
            if invalid_variant {
                return Err(RoutingError::InvalidReasoningVariant);
            }
            // 模型存在性必须包含被请求路由限制排除的 Provider；目录未知时不能断言模型不存在
            let mut scoped_providers = providers
                .iter()
                .filter(|id| self.registry().get(id).is_some())
                .peekable();
            if !matches!(destination, ModelTarget::Plugin(_))
                && scoped_providers.peek().is_some()
                && scoped_providers.all(|provider| {
                    self.exhaustive_provider_catalogs.contains(provider)
                        && !self.contains_public_model_for_provider(public_model, provider)
                })
            {
                return Err(RoutingError::ModelNotFound {
                    model: public_model.as_str().to_owned(),
                    mapped_model: self.mapped_model(public_model.as_str()),
                });
            }
            return Err(RoutingError::NoCapableProvider {
                model: public_model.as_str().to_owned(),
            });
        }

        Ok(self.model_plan(operation, account_scope, candidates))
    }

    fn search_target_fits(
        &self,
        provider: &ProviderKind,
        account: &ProviderAccountId,
        target: &UpstreamModelId,
        requested_tokens: Option<u64>,
    ) -> bool {
        let limit = self
            .provider_models
            .get(provider)
            .and_then(|models| models.get(target))
            .and_then(|model| model.account_metadata.get(account))
            .and_then(|meta| meta.max_output_tokens);
        requested_tokens
            .zip(limit)
            .is_none_or(|(requested, limit)| requested <= limit)
    }

    /// 辅助型号只标识搜索操作，账号与分组的模型权限按实际搜索目标判断
    fn native_web_search_candidates(
        &self,
        requested_model: &UpstreamModelId,
        protocol: &str,
        scope: &FrozenAccountScope,
        context: &RoutingContext,
        requested_tokens: Option<u64>,
    ) -> Option<Result<Vec<ProviderCandidate>, RoutingError>> {
        let mut candidates = None;
        let mut group_denied = false;
        for provider in self.available_provider_kinds(scope, context) {
            let Some(models) = self.provider_models.get(provider) else {
                continue;
            };
            // 当前范围已有原生型号时仍走普通路由，其他协议的同名模型不能接管 GenAI
            if models.get(requested_model).is_some_and(|model| {
                model.native_generation_protocols.contains(protocol)
                    && model.operations.contains_key(&OperationKind::Generate)
                    && model
                        .operation_accounts(OperationKind::Generate)
                        .is_none_or(|accounts| accounts.iter().any(|account| scope.allows(account)))
            }) {
                return None;
            }
            let Some(targets) = models.values().find_map(|model| {
                model
                    .dedicated_web_search
                    .as_deref()
                    .filter(|_| model.native_web_search_helper == Some(requested_model.as_str()))
            }) else {
                continue;
            };
            let candidates = candidates.get_or_insert_with(Vec::new);
            let mut accounts_by_target = BTreeMap::<_, BTreeSet<_>>::new();
            for (account, target) in targets {
                if scope.account_provider(account) != Some(provider) || !scope.allows(account) {
                    continue;
                }
                if !scope.allows_model(account, target.as_str()) {
                    group_denied |= scope.groups_deny_model(Some(target.as_str()));
                    continue;
                }
                if self.search_target_fits(provider, account, target, requested_tokens) {
                    accounts_by_target
                        .entry(target)
                        .or_default()
                        .insert(account.clone());
                }
            }
            for (target, accounts) in accounts_by_target {
                candidates.push(ProviderCandidate {
                    dedicated_web_search: true,
                    requires_direct_authentication: false,
                    provider: provider.clone(),
                    upstream_model: Some(target.clone()),
                    emulated_features: BTreeSet::new(),
                    account_scope: Arc::new(scope.restricted_to(&Default::default(), &accounts)),
                });
            }
        }
        candidates.map(|candidates| {
            if !candidates.is_empty() {
                Ok(candidates)
            } else if group_denied {
                Err(RoutingError::GroupModelDenied)
            } else {
                Err(RoutingError::WebSearchUnavailable)
            }
        })
    }

    fn model_plan(
        &self,
        operation: &Operation,
        account_scope: Arc<FrozenAccountScope>,
        candidates: impl Into<Arc<[ProviderCandidate]>>,
    ) -> RoutingPlan {
        RoutingPlan {
            request_body_limit: self.responses_max_decompressed_body_bytes(),
            max_same_account_retries: self.settings.values.max_same_account_retries,
            overload_wait_action: self.settings.values.overload_wait_action,
            overload_retry_delays_seconds: Arc::clone(
                &self.settings.values.overload_retry_delays_seconds,
            ),
            max_retry_after: std::time::Duration::from_secs(u64::from(
                self.settings.values.max_retry_after_seconds,
            )),
            config_revision: self.revision,
            prompt_rewrite: Arc::clone(&self.settings.prompt_rewrite),
            pricing: Arc::clone(&self.settings.values.pricing),
            openai_websocket_pool: *self.settings.values.openai_websocket_pool(),
            openai_request_settings: self.settings.values.openai_request_settings().clone(),
            request_location: self.settings.request_location.clone(),
            privacy: self.settings.privacy.clone(),
            account_error_protection: Arc::clone(&self.settings.account_error_protection),
            account_error_protection_revision: self
                .settings
                .values
                .account_error_protection_revision,
            account_selection_policy: self.settings.account_selection_policy,
            operation: operation.kind(),
            max_attempts: NonZeroU32::new(crate::settings::MAX_REQUEST_ATTEMPTS)
                .expect("constant request attempt limit is non-zero"),
            account_scope,
            candidates: candidates.into(),
        }
    }

    /// 为 Provider 自有端点冻结请求计划
    ///
    /// 注册端点按发布代次复核操作与账号授权，原生端点按 Provider 目录校验
    /// 两种端点都只产生一个目标，注册端点禁止重放
    pub fn plan_provider_endpoint(
        &self,
        provider: &ProviderKind,
        upstream_model: Option<&UpstreamModelId>,
        operation: &Operation,
        account_scope: Arc<FrozenAccountScope>,
        context: &RoutingContext,
    ) -> Result<RoutingPlan, RoutingError> {
        let unavailable = || RoutingError::NoCapableProviderEndpoint {
            provider: provider.as_str().to_owned(),
        };
        let registration = self
            .available_registration(provider, context)
            .ok_or_else(unavailable)?;
        let registered = match operation {
            Operation::ProviderHttp(request) => request.matched_endpoint(),
            _ => None,
        };
        let candidate_scope = if let Some(matched) = registered {
            if provider != &matched.provider
                || upstream_model != matched.upstream_model.as_ref()
                || operation.protocol() != "provider-http"
            {
                return Err(unavailable());
            }
            self.endpoint_scope(matched, &account_scope)?
        } else if matches!(registration.origin, ProviderOrigin::Builtin) {
            self.native_endpoint_scope(provider, upstream_model, operation, &account_scope)?
        } else {
            return Err(unavailable());
        };
        let candidate = ProviderCandidate {
            dedicated_web_search: false,
            requires_direct_authentication: false,
            provider: provider.clone(),
            upstream_model: upstream_model.cloned(),
            emulated_features: BTreeSet::new(),
            account_scope: candidate_scope,
        };
        let mut plan = self.model_plan(operation, account_scope, [candidate]);
        if registered.is_some() {
            plan.max_attempts = NonZeroU32::MIN;
            plan.max_same_account_retries = 0;
        }
        Ok(plan)
    }

    fn native_endpoint_scope(
        &self,
        provider: &ProviderKind,
        upstream_model: Option<&UpstreamModelId>,
        operation: &Operation,
        account_scope: &Arc<FrozenAccountScope>,
    ) -> Result<Arc<FrozenAccountScope>, RoutingError> {
        let available = upstream_model.is_none_or(|model| {
            matches!(
                self.model_target(model.as_str()),
                Some(ModelTarget::Builtin(_))
            )
        }) && account_scope.provider_kinds().contains(provider);
        if available
            && upstream_model
                .is_some_and(|model| account_scope.groups_deny_model(Some(model.as_str())))
        {
            return Err(RoutingError::GroupModelDenied);
        }
        if !available
            || upstream_model
                .is_some_and(|model| !account_scope.allows_provider_model(provider, model.as_str()))
        {
            return Err(RoutingError::NoCapableProviderEndpoint {
                provider: provider.as_str().to_owned(),
            });
        }
        // CountTokens 必须绑定目标模型；其余端点可选携带上游模型——Provider 原生
        // 端点（如 live 语音）借此让账号模型权限参与路由检查。
        let model_binding_valid = if matches!(operation.kind(), OperationKind::CountTokens) {
            upstream_model.is_some()
        } else {
            true
        };
        let mut candidate_scope = Arc::clone(account_scope);
        let model_capable = upstream_model.is_none_or(|model| {
            let Some(capabilities) = self
                .provider_models
                .get(provider)
                .and_then(|models| models.get(model))
            else {
                return !self.exhaustive_provider_catalogs.contains(provider);
            };
            if capabilities
                .match_operation(operation, &operation.capability_requirements())
                .is_none()
            {
                return false;
            }
            if let Some(accounts) = capabilities.operation_accounts(operation.kind()) {
                candidate_scope =
                    Arc::new(account_scope.restricted_to(&Default::default(), accounts));
                return candidate_scope.allows_provider_model(provider, model.as_str());
            }
            true
        });
        if !model_binding_valid || !model_capable {
            return Err(RoutingError::UnsupportedProviderEndpoint {
                provider: provider.as_str().to_owned(),
                operation: operation.kind().as_str(),
            });
        }
        Ok(candidate_scope)
    }
}
