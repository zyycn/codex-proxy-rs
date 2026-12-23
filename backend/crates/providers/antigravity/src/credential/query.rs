//! 合并同一账号身份的并发查询，所有等待者取消后释放请求与结果

use gateway_admin::ports::provider::ProviderAdminError;
use gateway_core::account::{
    CredentialRevision, OutboundProxy, ProviderAccount, ProviderAccountId,
};
use std::sync::{Arc, Mutex, Weak};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct QueryIdentity {
    account: ProviderAccountId,
    revision: CredentialRevision,
    proxy: Option<OutboundProxy>,
    user_agent: String,
    plan: Option<String>,
}

impl QueryIdentity {
    pub(super) fn new(account: &ProviderAccount, profile: &crate::profile::ClientProfile) -> Self {
        Self {
            account: account.id().clone(),
            revision: account.revision(),
            proxy: account.outbound_proxy().cloned(),
            user_agent: profile.user_agent(),
            plan: account.plan_type().map(str::to_owned),
        }
    }
}

type ResultSlot<T> = tokio::sync::Mutex<Option<Result<T, ProviderAdminError>>>;

pub(super) struct Queries<T, K = QueryIdentity> {
    entries: Mutex<Vec<(K, Weak<ResultSlot<T>>)>>,
}

impl<T, K> Default for Queries<T, K> {
    fn default() -> Self {
        Self {
            entries: Mutex::default(),
        }
    }
}

impl<T: Clone, K: Eq> Queries<T, K> {
    pub(super) async fn run(
        &self,
        identity: K,
        query: impl Future<Output = Result<T, ProviderAdminError>>,
    ) -> Result<T, ProviderAdminError> {
        let slot = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries.retain(|(_, value)| value.strong_count() > 0);
            match entries
                .iter()
                .find(|(key, _)| key == &identity)
                .and_then(|(_, value)| value.upgrade())
            {
                Some(slot) => slot,
                None => {
                    let slot = Arc::new(tokio::sync::Mutex::new(None));
                    entries.push((identity, Arc::downgrade(&slot)));
                    slot
                }
            }
        };
        let mut result = slot.lock().await;
        // 持有者取消时锁自动释放，等待者用自己的查询继续，不遗留后台任务
        if let Some(result) = result.as_ref() {
            return result.clone();
        }
        let value = query.await;
        *result = Some(value.clone());
        value
    }
}
