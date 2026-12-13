//! 账号目录的 Daybreak 资格与客户端可见档位

use super::*;
use gateway_core::operation::RawJsonPayload;
use gateway_protocol::request::Daybreak;
use serde_json::Value;

impl CodexCredentialCatalogSnapshot {
    pub(crate) fn daybreak_models(
        &self,
        account: &ProviderAccount,
    ) -> Option<&AccountDaybreakModels> {
        self.entries
            .get(&CodexCatalogScope::for_account(account))
            .map(|entry| &entry.content.daybreak)
    }

    pub(in crate::credential) fn supports_daybreak(
        &self,
        account: &ProviderAccount,
        model: &str,
        tier: Daybreak,
    ) -> bool {
        self.daybreak_models(account)
            .and_then(|tiers| tiers.get(&tier))
            .is_some_and(|ids| ids.contains(model))
    }

    // 发布路由能力时每份不同的目录只扫描一次，执行时仍须按当前账号复核
    pub(crate) fn daybreak_tiers(&self) -> BTreeMap<&str, BTreeSet<Daybreak>> {
        let mut tiers = BTreeMap::<&str, BTreeSet<Daybreak>>::new();
        for (content, _) in self.sources.iter() {
            for (tier, ids) in &content.daybreak {
                for id in ids {
                    tiers.entry(id).or_default().insert(*tier);
                }
            }
        }
        tiers
    }
}

// 只有经当前 Key 和模型政策过滤的同名来源能补充档位，其他原生字段仍取首选来源
pub(super) fn client_document(
    model: &CodexCatalogModel,
    source: &AccountDaybreakModels,
    tiers: &BTreeSet<Daybreak>,
) -> Result<RawJsonPayload, CodexCredentialCatalogError> {
    let missing = tiers
        .iter()
        .filter(|tier| {
            !source
                .get(tier)
                .is_some_and(|ids| ids.contains(model.request_model().as_str()))
        })
        .map(|tier| Value::from(tier.as_str()))
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Ok(model.document().clone());
    }
    let mut value: Value = serde_json::from_slice(model.document().body())
        .map_err(|_| CodexCredentialCatalogError::Cache)?;
    let programs = &mut value["available_access_programs"];
    if !programs.is_object() {
        *programs = serde_json::json!({});
    }
    let cyber = &mut programs["cyber"];
    if let Some(values) = cyber.as_array_mut() {
        values.extend(missing);
    } else {
        *cyber = Value::Array(missing);
    }
    programs["daybreak_availability"] = Value::from("available");
    let body = serde_json::to_vec(&value).map_err(|_| CodexCredentialCatalogError::Cache)?;
    RawJsonPayload::new("codex", body.into()).map_err(|_| CodexCredentialCatalogError::Cache)
}
