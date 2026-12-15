//! 同链请求的账号、用量与重放比较分派，平台证据只交给所属 Provider

use crate::model::observability::{ReplayEvidence, ReplaySample};
use crate::ports::provider::ProviderAdminRegistry;

impl ReplaySample {
    #[must_use]
    pub fn uncached_input_tokens(&self) -> Option<u64> {
        self.input_tokens?.checked_sub(self.cached_input_tokens?)
    }
}

impl ReplayEvidence {
    pub(super) fn compare_sent_attempts(&mut self, providers: &ProviderAdminRegistry) {
        // 比较后释放两条额外的轨迹，详情与诊断包只保留结论
        let before = self
            .before
            .as_mut()
            .and_then(|sample| sample.sent_attempt.take());
        let first = self
            .first
            .as_mut()
            .and_then(|sample| sample.sent_attempt.take());
        if let (Some(before), Some(first)) = (before, first)
            && before.provider_kind == first.provider_kind
            && let Ok(provider) = providers.require(&before.provider_kind)
        {
            self.comparison = provider.compare_replay(&before, &first);
        }
    }

    /// 账号切换以原续接与实际恢复为准，发送前失败时使用已确认的父请求
    #[must_use]
    pub fn account_changed(&self) -> Option<bool> {
        self.first.as_ref()?;
        let original = self
            .failure
            .account
            .as_ref()
            .or_else(|| self.before.as_ref()?.account.as_ref())?;
        Some(original != self.recovery.as_ref()?.account.as_ref()?)
    }
}
