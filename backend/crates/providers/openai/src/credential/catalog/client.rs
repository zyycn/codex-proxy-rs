//! 从 Key 可见的账号目录中选取模型来源，组装客户端条目

use super::*;
use crate::credential::{CODEX_AUTHENTICATION_KIND_OAUTH, CodexSelectionModel};
use gateway_core::operation::Feature;
use gateway_core::routing::{
    FrozenAccountScope, ModelPresentation, ProviderModelContent, ProviderModelDescriptor,
};
use gateway_protocol::anthropic::ANTHROPIC_PROTOCOL;

impl CodexCredentialCatalogService {
    /// 原生条目取自后台发现的账号目录；用当前账号版本和冻结的 Key 政策双重过滤
    pub async fn client_model_catalog(
        &self,
        scope: &FrozenAccountScope,
        protocol: &str,
        has_upstream_adapters: bool,
    ) -> Result<Vec<ProviderModelDescriptor>, CodexCredentialCatalogError> {
        let candidate_sources = self
            .cached()?
            .ok_or(CodexCredentialCatalogError::NoEligibleCredential)?
            .sources
            .clone();
        let ids = candidate_accounts(&candidate_sources, scope, protocol, has_upstream_adapters);
        let mut accounts = self.repository.list_for_accounts(&ids).await?;
        let mut snapshot = self
            .snapshot_after_cookies(&accounts)
            .await?
            .ok_or(CodexCredentialCatalogError::NoEligibleCredential)?;
        let now = SystemTime::now();
        // 正文来源变化后，旧代表账号不一定覆盖所有模型；一次核对冻结权限内的账号
        if !Arc::ptr_eq(&candidate_sources, &snapshot.sources)
            || accounts.len() != ids.len()
            || accounts.iter().any(|a| {
                !eligible_catalog_account(a, now)
                    || !snapshot
                        .entries
                        .contains_key(&CodexCatalogScope::for_account(a))
            })
        {
            let ids = scope.allowed_account_ids().cloned().collect::<Vec<_>>();
            accounts = self.repository.list_for_accounts(&ids).await?;
            snapshot = self
                .snapshot_after_cookies(&accounts)
                .await?
                .ok_or(CodexCredentialCatalogError::NoEligibleCredential)?;
        }
        snapshot.client_models(&accounts, scope, protocol, now)
    }
}

fn candidate_accounts(
    sources: &[CatalogSource],
    scope: &FrozenAccountScope,
    protocol: &str,
    has_upstream_adapters: bool,
) -> Vec<ProviderAccountId> {
    // 正文相同的账号只需核对每个模型在当前政策下的首选来源
    let mut candidates = BTreeSet::new();
    for (content, members) in sources {
        let Some(id) = members.iter().find(|id| scope.allows(id)) else {
            continue;
        };
        candidates.insert(id.clone());
        // 同一目录的账号可能绑定不同的适配器，不能让一个代表账号决定整组的档位
        if has_upstream_adapters
            && content.generation_protocol == protocol
            && !content.daybreak.is_empty()
        {
            candidates.extend(members.iter().filter(|id| scope.allows(id)).cloned());
            continue;
        }
        for id in &content.ids {
            if let Some(account) = members
                .iter()
                .find(|account| scope.allows_model(account, id))
            {
                candidates.insert(account.clone());
            }
        }
    }
    candidates.into_iter().collect()
}

impl CodexCredentialCatalogSnapshot {
    fn client_models(
        &self,
        accounts: &[ProviderAccount],
        scope: &FrozenAccountScope,
        protocol: &str,
        now: SystemTime,
    ) -> Result<Vec<ProviderModelDescriptor>, CodexCredentialCatalogError> {
        let mut selected = BTreeMap::new();
        let mut available = false;
        for account in accounts.iter().filter(|a| eligible_catalog_account(a, now)) {
            let Some(entry) = self.entries.get(&CodexCatalogScope::for_account(account)) else {
                continue;
            };
            available = true;
            // 一个账号目录来自同一协议，先筛选来源再合并同名条目
            if entry.content.generation_protocol != protocol {
                continue;
            }
            for (position, model) in entry.content.models.iter().enumerate() {
                let target = model.request_model().as_str();
                if !scope.allows_model(account.id(), target) {
                    continue;
                }
                let order = (
                    account.authentication_kind() != CODEX_AUTHENTICATION_KIND_OAUTH,
                    model.document().protocol() != "codex",
                    account.id(),
                    position,
                );
                let (best_order, best_model, feature_sources) = selected
                    .entry(model.request_model())
                    .or_insert_with(|| (order, model, BTreeMap::new()));
                if order < *best_order {
                    (*best_order, *best_model) = (order, model);
                }
                for (tier, ids) in &entry.content.daybreak {
                    if ids.contains(target)
                        && CodexSelectionModel::Requested(target).allows_account(account)
                    {
                        feature_sources
                            .entry(Feature::Daybreak(*tier))
                            .or_insert_with(Vec::new)
                            .push(account.id().clone());
                    }
                }
            }
        }
        if !available {
            return Err(CodexCredentialCatalogError::NoEligibleCredential);
        }
        let mut models: Vec<_> = selected.into_values().collect();
        models.sort_unstable_by_key(|(order, ..)| *order);
        Ok(models
            .into_iter()
            .map(|(_, model, feature_sources)| ProviderModelDescriptor {
                model: model.request_model().clone(),
                feature_sources,
                content: client_model_content(model, protocol),
            })
            .collect())
    }
}

fn client_model_content(model: &CodexCatalogModel, protocol: &str) -> ProviderModelContent {
    if protocol == ANTHROPIC_PROTOCOL {
        return ProviderModelContent::Adapted(ModelPresentation::new(
            Some(model.display_name().to_owned()),
            None,
        ));
    }
    if model.document().protocol() == "codex" {
        return ProviderModelContent::Native(model.document().clone());
    }
    let id = model.request_model().as_str();
    ProviderModelContent::Adapted(
        ModelPresentation::new(Some(id.to_owned()), None)
            .with_agent_tools(true, false)
            .with_hidden(is_specialized_api_model(id)),
    )
}

fn is_specialized_api_model(model: &str) -> bool {
    // 普通目录不提供 Codex 可见性；仅按已知的专用模型 ID 隐藏，保留未知 ID 和直接调用
    // 依据 https://developers.openai.com/api/docs/models 与 Codex 的语音通话模型
    matches!(
        model,
        "dall-e-2"
            | "dall-e-3"
            | "chatgpt-image-latest"
            | "gpt-image-1"
            | "gpt-image-1-mini"
            | "gpt-image-1.5"
            | "gpt-image-1.5-2025-12-16"
            | "gpt-image-2"
            | "gpt-image-2-2026-04-21"
            | "gpt-image-2.5-flare"
            | "gpt-image-2.5-flare-2026-09-08"
            | "gpt-image-2.5-sunburst"
            | "gpt-image-2.5-sunburst-2026-09-08"
            | "gpt-image-2.6-flare"
            | "gpt-image-2.6-sunburst"
            | "gpt-live-1"
            | "gpt-live-1-codex"
            | "gpt-live-transcribe"
            | "gpt-realtime"
            | "gpt-realtime-2025-08-28"
            | "gpt-realtime-1.5"
            | "gpt-realtime-2"
            | "gpt-realtime-2.1"
            | "gpt-realtime-2.1-mini"
            | "gpt-realtime-mini"
            | "gpt-realtime-mini-2025-10-06"
            | "gpt-realtime-mini-2025-12-15"
            | "gpt-realtime-translate"
            | "gpt-realtime-whisper"
            | "gpt-4o-realtime-preview"
            | "gpt-4o-realtime-preview-2024-10-01"
            | "gpt-4o-realtime-preview-2024-12-17"
            | "gpt-4o-realtime-preview-2025-06-03"
            | "gpt-4o-mini-realtime-preview"
            | "gpt-4o-mini-realtime-preview-2024-12-17"
            | "tts-1"
            | "tts-1-hd"
            | "gpt-4o-mini-tts"
            | "gpt-4o-mini-tts-2025-03-20"
            | "gpt-4o-mini-tts-2025-12-15"
    )
}
