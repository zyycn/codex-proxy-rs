//! 手动同步的外部价目来源；网络和外部文档解析由 Host 实现

use crate::model::{AdminError, pricing::PricingSyncPreview};
use async_trait::async_trait;
use gateway_core::metering::{ModelPriceOverride, TokenPriceOverride};
use std::collections::{BTreeMap, BTreeSet};

/// 文本参考价保留来源的上下文阈值和独立音频输入计价事实
#[derive(Debug, Clone)]
pub struct ExternalModelPrice {
    pub standard: TokenPriceOverride,
    pub long_context: Option<(u64, TokenPriceOverride)>,
    /// 音频输入需要独立费率；同价音频可直接使用文本输入单价
    pub has_distinct_audio_input_price: bool,
}

/// 外层键为来源目录，内层键为模型；无法解析为文本参考价的条目保留为 None
pub type ExternalPrices = BTreeMap<String, BTreeMap<String, Option<ExternalModelPrice>>>;

/// 消费方可导入的上下文阈值，以及是否可以独立采用文本输入单价
#[derive(Default, Clone, Copy)]
pub struct PricingSourcePolicy {
    pub long_context_tokens: Option<u64>,
    pub text_only_input: bool,
}

impl PricingSourcePolicy {
    fn accepts(self, source: &ExternalModelPrice) -> bool {
        (!source.has_distinct_audio_input_price || self.text_only_input)
            && source
                .long_context
                .as_ref()
                .is_none_or(|(threshold, _)| self.long_context_tokens == Some(*threshold))
    }

    fn price(self, source: &ExternalModelPrice) -> Option<ModelPriceOverride> {
        if !self.accepts(source) {
            return None;
        }
        let mut bands = BTreeMap::from([("standard".to_owned(), source.standard.clone())]);
        if let Some((_, rates)) = &source.long_context {
            bands.insert("long_standard".to_owned(), rates.clone());
        }
        Some(ModelPriceOverride {
            multiplier_bps: 10_000,
            bands,
        })
    }
}

/// Provider 明确登记的外部参考模型，不按名称前缀猜测不同产品的对应关系
pub struct PricingSourceModel {
    pub provider: String,
    pub model: String,
    pub policy: PricingSourcePolicy,
}

/// 同名外部目录可直接同步，跨平台模型只采用 Provider 登记的参考价
pub enum PricingCatalogSource {
    Direct(PricingSourcePolicy),
    References(BTreeMap<String, PricingSourceModel>),
}

/// 同一次同步用相同的来源声明选择外部目录并映射网关模型
pub struct PricingSourceScope {
    pub catalogs: BTreeMap<String, PricingCatalogSource>,
}

impl PricingSourceScope {
    pub fn vendors(&self) -> BTreeSet<&str> {
        let mut vendors = BTreeSet::new();
        for (kind, source) in &self.catalogs {
            match source {
                PricingCatalogSource::Direct(_) => {
                    vendors.insert(kind.as_str());
                }
                PricingCatalogSource::References(models) => {
                    vendors.extend(models.values().map(|model| model.provider.as_str()))
                }
            }
        }
        vendors
    }

    pub fn requires_catalog(&self, vendor: &str) -> bool {
        matches!(
            self.catalogs.get(vendor),
            Some(PricingCatalogSource::Direct(_))
        )
    }

    pub(crate) fn project(&self, source: ExternalPrices) -> Result<PricingSyncPreview, AdminError> {
        let mut result = PricingSyncPreview {
            prices: BTreeMap::new(),
            skipped: Vec::new(),
        };
        for (kind, catalog) in &self.catalogs {
            let mut prices = BTreeMap::new();
            let mut insert =
                |model: String, entry: Option<&ExternalModelPrice>, policy: PricingSourcePolicy| {
                    if let Some(price) = entry.and_then(|entry| policy.price(entry)) {
                        prices.insert(model, price);
                    } else {
                        result.skipped.push(format!("{kind}/{model}"));
                    }
                };
            match catalog {
                PricingCatalogSource::Direct(policy) => {
                    if let Some(models) = source.get(kind) {
                        for (model, entry) in models {
                            insert(model.clone(), entry.as_ref(), *policy);
                        }
                    }
                }
                PricingCatalogSource::References(models) => {
                    for (model, reference) in models {
                        let entry = source
                            .get(&reference.provider)
                            .and_then(|models| models.get(&reference.model))
                            .and_then(Option::as_ref);
                        insert(model.clone(), entry, reference.policy);
                    }
                }
            }
            if !prices.is_empty() {
                result.prices.insert(kind.clone(), prices);
            }
        }
        // 整份来源无可用单价时不能把已有同步价当作下架删除
        // 引用的型号可以全部下架，只要对应来源仍有消费方可以采用的价目
        if result.prices.is_empty()
            && !self.catalogs.values().any(|catalog| {
                let PricingCatalogSource::References(models) = catalog else {
                    return false;
                };
                models.values().any(|reference| {
                    source.get(&reference.provider).is_some_and(|prices| {
                        prices
                            .values()
                            .flatten()
                            .any(|price| reference.policy.accepts(price))
                    })
                })
            })
        {
            return Err(AdminError::bad_gateway(
                "无法读取 models.dev 价目，现有价格不变",
            ));
        }
        result.skipped.sort();
        Ok(result)
    }
}

#[async_trait]
pub trait PricingSource: Send + Sync {
    async fn fetch(&self, scope: &PricingSourceScope) -> Result<ExternalPrices, AdminError>;
}
