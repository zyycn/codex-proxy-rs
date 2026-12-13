//! 账号目录的 Daybreak 资格与客户端可见档位

use super::*;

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
