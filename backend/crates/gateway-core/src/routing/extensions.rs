//! 可发布能力集合的中立身份、静态目录与保活合同；不解释包格式、进程或管理配置

use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    sync::Arc,
};

use futures::future::BoxFuture;

use crate::routing::{
    ConfigRevision, ContributedModel, ContributedModelAlias, ContributedProvider, EndpointRegistry,
    ProviderKind, UpstreamModelId,
};

pub use crate::identity::{ExtensionPreparationError, ExtensionSetId};

/// 发布视图及在途请求持有引用；准备器只能用非拥有索引查找代次
pub trait ExtensionSetLease: Send + Sync {
    fn is_ready(&self) -> bool;

    /// 与集合一起冻结的目录事实，读取不调用插件进程
    fn model_aliases(&self) -> &[ContributedModelAlias] {
        &[]
    }

    fn models(&self) -> &[ContributedModel] {
        &[]
    }

    fn providers(&self) -> &[ContributedProvider] {
        &[]
    }

    fn endpoints(&self) -> Option<&EndpointRegistry> {
        None
    }

    /// 本次仍启用但准备失败的实例，用于隔离上次发布的目录名称
    fn failed_owners(&self) -> BTreeSet<&str> {
        BTreeSet::new()
    }

    /// 局部故障已有请求级处理计划时，集合仍可提供服务
    fn can_serve(&self) -> bool {
        self.is_ready()
    }
}

#[derive(Clone)]
pub struct ExtensionSetReference {
    id: ExtensionSetId,
    lease: Arc<dyn ExtensionSetLease>,
    alias_positions: Arc<HashMap<String, usize>>,
    platforms: Arc<HashMap<String, PlatformPosition>>,
    filtered_endpoints: Option<Arc<EndpointRegistry>>,
}

/// 无模型平台也参与注册，限定名只索引同一实例声明的能力
struct PlatformPosition {
    provider: usize,
    sources: HashMap<String, Vec<usize>>,
}

pub(super) struct QualifiedModel<'a> {
    pub provider: &'a ProviderKind,
    pub target: &'a UpstreamModelId,
    models: &'a [ContributedModel],
    positions: &'a [usize],
}

impl<'a> QualifiedModel<'a> {
    pub fn sources(&self) -> impl Iterator<Item = &'a ContributedModel> + use<'a> {
        let models = self.models;
        self.positions.iter().map(move |&i| &models[i])
    }
}

impl ExtensionSetReference {
    #[must_use]
    pub fn new(id: ExtensionSetId, lease: Arc<dyn ExtensionSetLease>) -> Self {
        // 同名别名以发布顺序中的首条为准，目录投影和请求查找共享这一结果
        let mut alias_positions = HashMap::new();
        for (position, alias) in lease.model_aliases().iter().enumerate() {
            alias_positions
                .entry(alias.id.as_str().to_owned())
                .or_insert(position);
        }
        let mut platforms = HashMap::new();
        let mut seen = BTreeSet::new();
        for (position, entry) in lease.providers().iter().enumerate() {
            let id = entry.provider.as_str();
            // 有歧义的平台不能按注册顺序决定归属，其他平台仍可发布
            if !seen.insert(id) {
                platforms.remove(id);
                continue;
            }
            if !super::valid_provider_id(id)
                || entry.owner.trim().is_empty()
                || entry.plugin_id.trim().is_empty()
                || entry.owner.chars().any(char::is_control)
                || entry.plugin_id.chars().any(char::is_control)
            {
                continue;
            }
            platforms.insert(
                id.to_owned(),
                PlatformPosition {
                    provider: position,
                    sources: HashMap::new(),
                },
            );
        }
        for (position, model) in lease.models().iter().enumerate() {
            let Some((prefix, name)) = model.id.as_str().split_once('/') else {
                continue;
            };
            let Some(entry) = platforms.get_mut(prefix) else {
                continue;
            };
            let platform = &lease.providers()[entry.provider];
            if !name.is_empty()
                && platform.provider == model.provider
                && platform.owner == model.owner
                && platform.models.contains_key(&model.id)
            {
                entry
                    .sources
                    .entry(name.to_owned())
                    .or_default()
                    .push(position);
            }
        }
        let filtered_endpoints = lease
            .endpoints()
            .and_then(|table| table.filtered(|id| platforms.contains_key(id.as_str())))
            .map(Arc::new);
        Self {
            id,
            lease,
            alias_positions: Arc::new(alias_positions),
            platforms: Arc::new(platforms),
            filtered_endpoints,
        }
    }
    #[must_use]
    pub const fn id(&self) -> &ExtensionSetId {
        &self.id
    }
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.lease.is_ready()
    }
    #[must_use]
    pub fn can_serve(&self) -> bool {
        self.lease.can_serve()
    }

    #[must_use]
    pub fn model_aliases(&self) -> &[ContributedModelAlias] {
        self.lease.model_aliases()
    }

    pub(super) fn failed_owners(&self) -> BTreeSet<&str> {
        self.lease.failed_owners()
    }

    pub(super) fn model_alias(&self, id: &str) -> Option<&ContributedModelAlias> {
        self.alias_positions
            .get(id)
            .map(|&position| &self.model_aliases()[position])
    }

    pub(super) fn effective_model_aliases(&self) -> impl Iterator<Item = &ContributedModelAlias> {
        let aliases = self.model_aliases();
        self.alias_positions
            .values()
            .map(|&position| &aliases[position])
    }

    #[must_use]
    pub fn models(&self) -> &[ContributedModel] {
        self.lease.models()
    }

    #[must_use]
    pub fn providers(&self) -> &[ContributedProvider] {
        self.lease.providers()
    }

    #[must_use]
    pub fn provider(&self, kind: &ProviderKind) -> Option<&ContributedProvider> {
        let entry = self.platforms.get(kind.as_str())?;
        Some(&self.providers()[entry.provider])
    }

    pub(super) fn registered_providers(&self) -> impl Iterator<Item = &ContributedProvider> {
        self.platforms
            .values()
            .map(|entry| &self.providers()[entry.provider])
    }

    #[must_use]
    pub fn endpoints(&self) -> Option<&EndpointRegistry> {
        self.lease.endpoints()
    }

    pub(super) fn registered_endpoints(&self) -> Option<&EndpointRegistry> {
        self.filtered_endpoints
            .as_deref()
            .or_else(|| self.endpoints())
    }

    pub(super) fn qualified_model(&self, id: &str) -> Option<QualifiedModel<'_>> {
        let (prefix, name) = id.split_once('/')?;
        let entry = self.platforms.get(prefix)?;
        let platform = &self.providers()[entry.provider];
        Some(QualifiedModel {
            provider: &platform.provider,
            target: platform.models.get(id)?,
            models: self.models(),
            positions: entry.sources.get(name)?,
        })
    }
}

impl fmt::Debug for ExtensionSetReference {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExtensionSetReference")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// 准备阶段读取与请求快照相同的持久 revision；不得自行发布当前代次
pub trait ExtensionPreparationPort: Send + Sync {
    /// 初始发布尚无可读快照，注册阶段沿用本次编译的正文预算
    fn prepare_with_request_body_limit(
        &self,
        revision: ConfigRevision,
        _request_body_limit: usize,
    ) -> BoxFuture<'_, Result<ExtensionSetReference, ExtensionPreparationError>> {
        self.prepare(revision)
    }

    fn prepare(
        &self,
        revision: ConfigRevision,
    ) -> BoxFuture<'_, Result<ExtensionSetReference, ExtensionPreparationError>>;
}
