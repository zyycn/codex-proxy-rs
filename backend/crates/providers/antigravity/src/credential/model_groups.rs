//! 从上游分组声明解析思考档位及其来源账号

use crate::transport::Catalog;
use gateway_core::{
    account::AccountCatalogObservation,
    routing::{ReasoningModelVariant, UpstreamModelId},
};
use std::collections::BTreeMap;

pub(super) fn collect(
    groups: &mut BTreeMap<UpstreamModelId, BTreeMap<String, ReasoningModelVariant>>,
    catalog: &Catalog,
    accounts: &[AccountCatalogObservation],
) {
    for (experience, model) in &catalog.models {
        let Some(group) = model.0.get("modelId").and_then(serde_json::Value::as_str) else {
            continue;
        };
        // 体验声明实际档位；supportedThinkingLevels 只是模型能力，不能据此拼接体验 ID
        let Some(level) = model
            .0
            .get("generationConfig")
            .and_then(|config| config.pointer("/thinkingConfig/thinkingLevel"))
            .and_then(serde_json::Value::as_str)
            .filter(|level| matches!(*level, "MINIMAL" | "LOW" | "MEDIUM" | "HIGH" | "XHIGH"))
        else {
            continue;
        };
        if group == experience {
            continue;
        }
        let Ok(group_id) = UpstreamModelId::new(group) else {
            continue;
        };
        let Ok(target) = UpstreamModelId::new(experience) else {
            continue;
        };
        let variant = groups
            .entry(group_id)
            .or_default()
            .entry(level.to_ascii_lowercase())
            .or_insert_with(|| ReasoningModelVariant {
                model: target.clone(),
                accounts: Default::default(),
            });
        // 不将同档位的另一体验来源账号附到当前目标上
        if variant.model == target {
            variant
                .accounts
                .extend(accounts.iter().map(|account| account.account_id.clone()));
        }
    }
}
