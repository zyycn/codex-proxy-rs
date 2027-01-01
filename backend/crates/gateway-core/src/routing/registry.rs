//! 同一发布快照中的平台归属、模型能力和端点查询

use super::{
    ContributedModel, ModelCapabilities, ProviderEndpoint, ProviderKind, PublicModelId,
    RuntimeSnapshot, snapshot::ModelTarget,
};

/// 管理端配置与发布端共同接受的独立平台标识
#[must_use]
pub fn valid_provider_id(id: &str) -> bool {
    id.len() <= 64
        && id.strip_prefix("p-").is_some_and(|slug| {
            !slug.is_empty()
                && !slug.starts_with('-')
                && !slug.ends_with('-')
                && slug
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
}

/// 在平台注册时确定，不能根据请求、模型或当前安装情况反推历史归属
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderOrigin {
    Builtin,
    Plugin {
        instance_id: String,
        plugin_id: String,
    },
}

impl ProviderOrigin {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Plugin { .. } => "plugin",
        }
    }

    #[must_use]
    pub fn instance_id(&self) -> Option<&str> {
        match self {
            Self::Builtin => None,
            Self::Plugin { instance_id, .. } => Some(instance_id),
        }
    }

    #[must_use]
    pub fn plugin_id(&self) -> Option<&str> {
        match self {
            Self::Builtin => None,
            Self::Plugin { plugin_id, .. } => Some(plugin_id),
        }
    }
}

/// 从不可变快照借用目录和执行目标，保留请求级模型映射
#[derive(Clone, Copy)]
pub struct ProviderRegistryView<'a> {
    pub(super) snapshot: &'a RuntimeSnapshot,
}

#[derive(Clone, Copy)]
pub struct ProviderRegistration<'a> {
    pub id: &'a ProviderKind,
    pub origin: &'a ProviderOrigin,
    registry: ProviderRegistryView<'a>,
}

/// 原生目录与适配器可同时声明一个模型，不能把两者的能力合并后复用到所有账号
#[derive(Debug)]
pub struct RegisteredModel<'a> {
    pub upstream: &'a str,
    pub native: Option<&'a ModelCapabilities>,
    pub contributions: Vec<&'a ContributedModel>,
}

impl RuntimeSnapshot {
    #[must_use]
    pub const fn registry(&self) -> ProviderRegistryView<'_> {
        ProviderRegistryView { snapshot: self }
    }
}

impl<'a> ProviderRegistryView<'a> {
    #[must_use]
    pub fn get(self, provider: &ProviderKind) -> Option<ProviderRegistration<'a>> {
        let (id, origin) = self.snapshot.providers.get_key_value(provider)?;
        Some(ProviderRegistration {
            id,
            origin,
            registry: self,
        })
    }

    #[must_use]
    pub fn origin(self, provider: &ProviderKind) -> Option<&'a ProviderOrigin> {
        self.snapshot.providers.get(provider)
    }

    pub fn iter(self) -> impl ExactSizeIterator<Item = ProviderRegistration<'a>> {
        self.snapshot
            .providers
            .iter()
            .map(move |(id, origin)| ProviderRegistration {
                id,
                origin,
                registry: self,
            })
    }

    /// 只返回实际声明的能力，不把发现型平台的未知模型透传解释成注册
    #[must_use]
    pub fn resolve_model(
        self,
        provider: &ProviderKind,
        model: &'a PublicModelId,
    ) -> Option<RegisteredModel<'a>> {
        let registration = self.get(provider)?;
        let target = self.snapshot.model_target(model.as_str())?;
        if !registration.owns(model, &target) {
            return None;
        }
        let upstream = target.upstream();
        let sources = RegisteredModel {
            upstream,
            native: registration.native(upstream),
            contributions: registration.contributions(model, &target),
        };
        (sources.native.is_some() || !sources.contributions.is_empty()).then_some(sources)
    }

    pub fn capabilities(
        self,
        provider: &ProviderKind,
        model: &'a PublicModelId,
    ) -> impl Iterator<Item = &'a ModelCapabilities> {
        self.resolve_model(provider, model)
            .into_iter()
            .flat_map(|model| {
                model.native.into_iter().chain(
                    model
                        .contributions
                        .into_iter()
                        .map(|source| &source.capabilities),
                )
            })
    }
}

impl<'a> ProviderRegistration<'a> {
    pub(super) fn owns(self, model: &PublicModelId, target: &ModelTarget<'_>) -> bool {
        match target {
            ModelTarget::Plugin(platform) => platform.provider == self.id,
            ModelTarget::Builtin(_) => {
                matches!(self.origin, ProviderOrigin::Builtin)
                    && self
                        .registry
                        .snapshot
                        .model_alias(model.as_str())
                        .is_none_or(|alias| &alias.provider == self.id)
            }
        }
    }

    pub(super) fn native(self, upstream: &str) -> Option<&'a ModelCapabilities> {
        self.registry
            .snapshot
            .provider_models
            .get(self.id)?
            .get(upstream)
    }

    pub(super) fn contributions<'m>(
        self,
        model: &PublicModelId,
        target: &ModelTarget<'m>,
    ) -> Vec<&'m ContributedModel>
    where
        'a: 'm,
    {
        match target {
            ModelTarget::Plugin(platform) => platform.sources().collect(),
            ModelTarget::Builtin(_) => self
                .registry
                .snapshot
                .contributed_models()
                .iter()
                .filter(|source| &source.provider == self.id && &source.id == model)
                .collect(),
        }
    }

    #[must_use]
    pub fn models(self) -> Vec<PublicModelId> {
        let snapshot = self.registry.snapshot;
        let mut models = snapshot.public_models_for_provider(self.id);
        if matches!(self.origin, ProviderOrigin::Builtin) {
            models.retain(|model| self.registry.resolve_model(self.id, model).is_some());
        }
        models
    }

    pub fn endpoints(self) -> impl Iterator<Item = &'a ProviderEndpoint> {
        self.registry
            .snapshot
            .extensions()
            .and_then(|generation| generation.endpoints())
            .into_iter()
            .flat_map(move |table| table.for_provider(self.id))
    }
}
