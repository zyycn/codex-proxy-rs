//! 快照编译与客户端读取需要的 Provider 目录合同，不暴露执行或账号选择能力

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use futures::future::BoxFuture;

use crate::account::ProviderAccountId;
use crate::identity::ProviderKind;
use crate::operation::{Feature, RawJsonPayload};

use super::{
    ModelCapabilities, ModelPresentation, PublicModelId, PublicModelProfile, UpstreamModelId,
};

/// Provider 声明的推理档位目标及确认该分组成员关系的账号
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningModelVariant {
    pub model: UpstreamModelId,
    pub accounts: BTreeSet<ProviderAccountId>,
}

/// 上游账号的客户端发现声明，未声明时仍可按模型 ID 发现
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AgentModelListing {
    #[default]
    Unspecified,
    Hidden,
    Listed {
        order: usize,
        display_name: String,
    },
}

/// 具体型号在单个账号目录中声明的展示和输出限制
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountModelMetadata {
    pub agent_listing: AgentModelListing,
    pub max_output_tokens: Option<u64>,
}

/// 可执行公开模型及当前账号范围内的目录来源，不应用客户端展示规则
#[derive(Debug)]
pub struct ExecutableModelMetadata<'a> {
    pub model: PublicModelId,
    pub sources: Vec<ModelMetadataSource<'a>>,
}

/// 来源只暴露目标型号与元数据，不暴露账号身份；未声明账号级元数据时为 None
#[derive(Debug)]
pub struct ModelMetadataSource<'a> {
    pub target: &'a UpstreamModelId,
    pub metadata: Option<&'a AccountModelMetadata>,
}

/// 扩展集合持有的直接模型别名；执行与元数据仍归属内置 Provider
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContributedModelAlias {
    pub owner: String,
    pub id: PublicModelId,
    pub provider: ProviderKind,
    pub target: UpstreamModelId,
}

/// 本代独立平台的限定名与实际型号，账号和协议能力由同一实例的模型贡献提供
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContributedProvider {
    pub owner: String,
    pub plugin_id: String,
    pub provider: ProviderKind,
    pub models: BTreeMap<PublicModelId, UpstreamModelId>,
}

/// 适配器或独立平台的冻结账号支持事实，没有选择账号或改写请求的能力
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContributedModel {
    pub owner: String,
    pub protocol: String,
    pub id: PublicModelId,
    pub provider: ProviderKind,
    pub accounts: Arc<BTreeSet<ProviderAccountId>>,
    pub capabilities: ModelCapabilities,
    pub presentation: ModelPresentation,
}

impl ContributedModel {
    pub(crate) fn public_profile(&self) -> PublicModelProfile {
        PublicModelProfile::new(self.id.clone(), self.presentation.clone())
    }
}

/// Provider 客户端目录条目；缺少原生协议正文时使用已编译的通用画像
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderModelDescriptor {
    pub model: UpstreamModelId,
    pub content: ProviderModelContent,
    /// 需要在完成公开模型映射后复核的原生能力及其授权来源
    pub feature_sources: BTreeMap<Feature, Vec<ProviderAccountId>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderModelContent {
    Native(RawJsonPayload),
    Adapted(ModelPresentation),
}

/// 客户端入口指定目录用途，同一协议下可以同时提供生成与自定义操作
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelCatalogFilter<'a> {
    Protocol(&'a str),
    Generation(&'a str),
}

impl<'a> ModelCatalogFilter<'a> {
    #[must_use]
    pub const fn protocol(self) -> &'a str {
        match self {
            Self::Protocol(protocol) | Self::Generation(protocol) => protocol,
        }
    }
}

/// 对外目录按条目保留原生正文或使用通用画像适配
#[derive(Debug, Clone)]
pub enum PublicModelDescriptor {
    Native {
        model: PublicModelId,
        payload: RawJsonPayload,
        features: BTreeSet<Feature>,
    },
    Adapted(PublicModelProfile),
}

impl PublicModelDescriptor {
    #[must_use]
    pub fn into_model(self) -> PublicModelId {
        match self {
            Self::Native { model, .. } => model,
            Self::Adapted(profile) => profile.model,
        }
    }
}

impl ProviderModelDescriptor {
    pub(crate) fn for_public_model(
        &self,
        model: PublicModelId,
        contributed: &BTreeMap<&PublicModelId, &ModelPresentation>,
        eligible: impl Fn(Feature, &[ProviderAccountId]) -> bool,
    ) -> PublicModelDescriptor {
        match &self.content {
            ProviderModelContent::Native(payload) => PublicModelDescriptor::Native {
                model,
                payload: payload.clone(),
                features: self
                    .feature_sources
                    .iter()
                    .filter_map(|(feature, accounts)| {
                        eligible(*feature, accounts).then_some(*feature)
                    })
                    .collect(),
            },
            ProviderModelContent::Adapted(presentation) => {
                let presentation = contributed.get(&model).copied().unwrap_or(presentation);
                PublicModelDescriptor::Adapted(PublicModelProfile::new(model, presentation.clone()))
            }
        }
    }
}

/// Provider 实时目录编译后的单模型能力
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderModelCapabilities {
    upstream_model: UpstreamModelId,
    capabilities: ModelCapabilities,
    presentation: Option<ModelPresentation>,
    pub(super) catalog_accounts: Option<Arc<BTreeSet<ProviderAccountId>>>,
}

impl ProviderModelCapabilities {
    #[must_use]
    pub const fn new(upstream_model: UpstreamModelId, capabilities: ModelCapabilities) -> Self {
        Self {
            upstream_model,
            capabilities,
            presentation: None,
            catalog_accounts: None,
        }
    }

    #[must_use]
    pub fn with_presentation(mut self, presentation: ModelPresentation) -> Self {
        self.presentation = Some(presentation);
        self
    }

    /// 声明发现此模型的账号；仅用于目录可见性，不作为推理能力白名单
    #[must_use]
    pub fn with_catalog_accounts(self, accounts: BTreeSet<ProviderAccountId>) -> Self {
        self.with_shared_catalog_accounts(Arc::new(accounts))
    }

    /// 同一发布代次的多个模型可以共用一份目录来源
    #[must_use]
    pub fn with_shared_catalog_accounts(
        mut self,
        accounts: Arc<BTreeSet<ProviderAccountId>>,
    ) -> Self {
        self.catalog_accounts = Some(accounts);
        self
    }

    /// 未提供账号来源的 Provider 沿用 Provider 级目录；空集合表示无可展示来源
    #[must_use]
    pub fn catalog_accounts(&self) -> Option<&BTreeSet<ProviderAccountId>> {
        self.catalog_accounts.as_deref()
    }

    #[must_use]
    pub const fn upstream_model(&self) -> &UpstreamModelId {
        &self.upstream_model
    }

    #[must_use]
    pub const fn capabilities(&self) -> &ModelCapabilities {
        &self.capabilities
    }

    #[must_use]
    pub const fn presentation(&self) -> Option<&ModelPresentation> {
        self.presentation.as_ref()
    }
}

/// Provider 实时目录成功发布后的进程内单调代次
///
/// 代次只表达“目录内容已经变化”，不承载模型、ETag 或 Provider 私有数据
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProviderCatalogGeneration(u64);

impl ProviderCatalogGeneration {
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// 目录未知，不能据此判定某个模型不存在；不携带执行错误或上游协议细节
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("provider model catalog is unavailable")]
pub struct ProviderCatalogUnavailable;

/// 快照编译与对账使用的对象安全目录端口
pub trait ProviderCatalogPort: Send + Sync {
    /// 目录和配置均已稳定，发布前可以在本代次内绑定执行器
    fn prepare_registry(&self, _snapshot: &super::RuntimeSnapshot) {}

    /// Provider 解释认证类型，快照只冻结直连事实；未知扩展不默认获得转供资格
    fn is_direct_account(&self, _provider: &ProviderKind, _authentication_kind: &str) -> bool {
        false
    }

    /// 目录是否完整到足以根据缺项拒绝请求；发现型目录交由上游验证模型名
    fn model_catalog_is_exhaustive(&self, _provider: &ProviderKind) -> bool {
        true
    }

    /// 返回当前冻结视图内全部 Provider 的目录代次
    ///
    /// 即使某个目录暂时不可读，也必须保留它的 Provider 与最近成功发布的代次
    fn catalog_generations(&self) -> BTreeMap<ProviderKind, ProviderCatalogGeneration>;

    /// 查询模型发现事实；只有完整目录的空列表能证明无模型，失败表示未知
    fn query_model_capabilities(
        &self,
        provider: &ProviderKind,
    ) -> BoxFuture<'_, Result<Vec<ProviderModelCapabilities>, ProviderCatalogUnavailable>>;
}
