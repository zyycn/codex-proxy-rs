//! 纯 Cookie 写回期间的目录交接；不预测未提交的凭据归属

use super::*;
use gateway_core::account::SessionDataRevision;
use tokio::sync::watch;

pub(in crate::credential) struct CookiePublication<'a> {
    catalog: &'a CodexCredentialCatalogService,
    old: CodexCatalogScope,
    next: CodexCatalogScope,
    _done: watch::Sender<()>,
    committed: bool,
}

impl CodexCredentialCatalogService {
    pub(in crate::credential) fn begin_cookie_update(
        &self,
        account: &ProviderAccount,
    ) -> Result<CookiePublication<'_>, CodexCredentialCatalogError> {
        let old = CodexCatalogScope::for_account(account);
        let mut next = old.clone();
        next.revision = old
            .revision
            .next()
            .map_err(|_| CodexCredentialCatalogError::ConcurrentUpdate)?;
        let (done, wait) = watch::channel(());
        let mut cache = self
            .cache
            .write()
            .map_err(|_| CodexCredentialCatalogError::Cache)?;
        let Entry::Vacant(slot) = cache.cookie_updates.entry(next.clone()) else {
            return Err(CodexCredentialCatalogError::ConcurrentUpdate);
        };
        slot.insert(wait);
        Ok(CookiePublication {
            catalog: self,
            old,
            next,
            _done: done,
            committed: false,
        })
    }

    /// PostgreSQL 提交可能先于内存发布；只有读到待交接版本的请求才等，不持锁跨 await
    pub(in crate::credential) async fn snapshot_after_cookies(
        &self,
        accounts: &[ProviderAccount],
    ) -> Result<Option<Arc<CodexCredentialCatalogSnapshot>>, CodexCredentialCatalogError> {
        let waits = {
            let cache = self
                .cache
                .read()
                .map_err(|_| CodexCredentialCatalogError::Cache)?;
            if cache.cookie_updates.is_empty() {
                return Ok(cache.snapshot.clone());
            }
            let waits: Vec<_> = accounts
                .iter()
                .filter_map(|account| {
                    cache
                        .cookie_updates
                        .get(&CodexCatalogScope::for_account(account))
                        .cloned()
                })
                .collect();
            if waits.is_empty() {
                return Ok(cache.snapshot.clone());
            }
            waits
        };
        for mut wait in waits {
            let _ = wait.changed().await;
        }
        self.cached()
    }
}

impl CookiePublication<'_> {
    pub(in crate::credential) fn committed(mut self, outcome: SessionDataRevision) {
        self.committed = true;
        if !outcome.same_plan || outcome.revision != self.next.revision {
            return;
        }
        let _writer = self
            .catalog
            .publication
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut cache = self
            .catalog
            .cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(snapshot) = cache.snapshot.as_mut()
            && snapshot.entries.contains_key(&self.old)
            && !snapshot.entries.contains_key(&self.next)
        {
            // 正文和来源账号未变，不重算公共模型或刷新时间；较新的目录绝不回退
            let entries = &mut Arc::make_mut(snapshot).entries;
            if let Some(entry) = entries.remove(&self.old) {
                entries.insert(self.next.clone(), entry);
            }
        }
        if let Some(work) = cache.refreshes.remove(&self.old) {
            cache.refreshes.entry(self.next.clone()).or_insert(work);
            self.catalog.retry_changed.notify_one();
        }
        // 仅启动恢复会整体替换快照；正常刷新按账号防止旧结果覆盖，不打断其他账号
        if !cache.restored {
            cache.revision = cache.revision.wrapping_add(1);
        }
    }
}

impl Drop for CookiePublication<'_> {
    fn drop(&mut self) {
        self.catalog
            .cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cookie_updates
            .remove(&self.next);
        if !self.committed {
            self.catalog.schedule_refresh();
        }
        // sender 随 guard 释放；冲突或取消不能把未确认的目录暴露给新凭据
    }
}
