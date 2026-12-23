//! 从上游分组声明解析思考档位及其来源账号

use crate::transport::Catalog;
use gateway_core::{
    account::AccountCatalogObservation,
    routing::{ReasoningModelVariant, UpstreamModelId},
};
use serde_json::Value;
use std::collections::{BTreeMap, btree_map::Entry};

type Groups = BTreeMap<UpstreamModelId, BTreeMap<String, ReasoningModelVariant>>;

pub(super) fn collect(
    groups: &mut Groups,
    catalog: &Catalog,
    accounts: &[AccountCatalogObservation],
) {
    if let Some(declarations) = catalog
        .metadata
        .get("groupedModels")
        .and_then(Value::as_object)
    {
        for (group, description) in declarations {
            let Some(levels) = description["supportedThinkingLevels"].as_array() else {
                continue;
            };
            for level in levels {
                let Some(suffix) = level["thinkingSuffix"].as_str() else {
                    continue;
                };
                if !suffix
                    .split('-')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric()))
                {
                    continue;
                }
                // Cloud Code 的档位声明只在同一份目录包含对应型号时生效
                let level = suffix.to_ascii_lowercase();
                let target = format!("{group}-{level}");
                if catalog.models.contains_key(&target) {
                    record(groups, accounts, group, level, target);
                }
            }
        }
    } else if catalog.metadata.contains_key("agySurfaceConfig") {
        // AICode 直接指定体验 ID，不能用模型支持的档位推测体验名称
        for (experience, model) in &catalog.models {
            if let Some(group) = model.0.get("modelId").and_then(Value::as_str)
                && group != experience
                && let Some(level) = model.thinking_level()
            {
                record(
                    groups,
                    accounts,
                    group,
                    level.to_ascii_lowercase(),
                    experience.clone(),
                );
            }
        }
    }
}

fn record(
    groups: &mut Groups,
    accounts: &[AccountCatalogObservation],
    group: &str,
    level: String,
    target: String,
) {
    let (Ok(group), Ok(model)) = (UpstreamModelId::new(group), UpstreamModelId::new(target)) else {
        return;
    };
    // 同组同档位可能对应不同型号，只合并确认了当前目标的来源账号
    let variant = match groups.entry(group).or_default().entry(level) {
        Entry::Vacant(entry) => entry.insert(ReasoningModelVariant {
            model,
            accounts: Default::default(),
        }),
        Entry::Occupied(entry) if entry.get().model == model => entry.into_mut(),
        Entry::Occupied(mut entry) => {
            // 每档只有一个目标，按最小来源账号 ID 稳定选择，不依赖 Store 返回顺序
            let first = accounts.iter().map(|account| &account.account_id).min();
            if first >= entry.get().accounts.first() {
                return;
            }
            entry.insert(ReasoningModelVariant {
                model,
                accounts: Default::default(),
            });
            entry.into_mut()
        }
    };
    variant
        .accounts
        .extend(accounts.iter().map(|account| account.account_id.clone()));
}
