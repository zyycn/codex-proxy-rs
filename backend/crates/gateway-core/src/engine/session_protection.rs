//! 客户端逻辑会话的准入、上游失败反馈及成功清理

use std::{sync::Arc, time::Duration};

use futures::future::BoxFuture;
use uuid::Uuid;

use super::account_protection::{bounded, upstream_facts};
use crate::{
    account::CompiledProtectionRules,
    error::{GatewayError, ProviderError, StoreError},
    operation::Operation,
    policy::ClientApiKeyId,
    routing::RuntimeSnapshot,
};

/// 只按客户端与逻辑会话隔离，同一会话换号或切换模型仍受保护
pub struct SessionProtectionKey {
    pub client_key_id: ClientApiKeyId,
    pub session_id: String,
    pub revision: u64,
}

pub enum SessionProtectionState {
    Active { last_failure: Option<Uuid> },
    Frozen(Duration),
}

#[derive(Clone, Copy)]
pub struct SessionFailureLimits {
    pub threshold: u32,
    pub window: Duration,
    pub duration: Duration,
}

pub trait SessionProtectionStore: Send + Sync {
    fn load<'a>(
        &'a self,
        key: &'a SessionProtectionKey,
    ) -> BoxFuture<'a, Result<SessionProtectionState, StoreError>>;

    /// 原子计数并返回是否已冻结，已有冻结不续期
    fn failure<'a>(
        &'a self,
        key: &'a SessionProtectionKey,
        version: Uuid,
        limits: SessionFailureLimits,
    ) -> BoxFuture<'a, Result<bool, StoreError>>;

    /// 只清除准入时看到或本请求最后写入的计数
    fn success<'a>(
        &'a self,
        key: &'a SessionProtectionKey,
        expected: Uuid,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
}

pub(super) struct SessionGuard {
    store: Arc<dyn SessionProtectionStore>,
    key: Arc<SessionProtectionKey>,
    last_failure: Option<Uuid>,
    rules: Arc<CompiledProtectionRules>,
    limits: SessionFailureLimits,
}

impl SessionGuard {
    pub(super) async fn admit(
        store: &Arc<dyn SessionProtectionStore>,
        snapshot: &RuntimeSnapshot,
        client_key_id: &ClientApiKeyId,
        operation: &Operation,
    ) -> Result<Option<Self>, GatewayError> {
        let Some(rules) = snapshot.session_protection_rules() else {
            return Ok(None);
        };
        let Operation::Generate(generate) = operation else {
            return Ok(None);
        };
        let Some(id) = generate.client_session_id() else {
            return Ok(None);
        };
        let settings = snapshot.settings();
        let policy = &settings.session_error_protection;
        let key = Arc::new(SessionProtectionKey {
            client_key_id: client_key_id.clone(),
            session_id: id.to_owned(),
            revision: settings.session_error_protection_revision,
        });
        let last_failure = match bounded(store.load(&key)).await {
            Ok(Ok(SessionProtectionState::Active { last_failure })) => last_failure,
            Ok(Ok(SessionProtectionState::Frozen(remaining))) => {
                let seconds = remaining.as_millis().div_ceil(1000).max(1);
                return Err(GatewayError::session_frozen(
                    policy
                        .message
                        .replace("{remaining_seconds}", &seconds.to_string()),
                    remaining,
                ));
            }
            _ => {
                tracing::warn!("session protection state could not be read");
                return Ok(None);
            }
        };
        Ok(Some(Self {
            store: Arc::clone(store),
            key,
            last_failure,
            rules: Arc::clone(rules),
            limits: SessionFailureLimits {
                threshold: policy.threshold,
                window: Duration::from_secs(policy.window_seconds),
                duration: Duration::from_secs(policy.duration_seconds),
            },
        }))
    }

    /// 仅匹配真实上游字段，反馈随协调器的待决失败保留，恢复轮询不会重复计数
    pub(super) fn failure(
        &mut self,
        provider: &str,
        error: &ProviderError,
    ) -> Option<BoxFuture<'static, bool>> {
        let facts = upstream_facts(provider, error)?;
        if self.rules.matching_rules(facts).is_empty() {
            return None;
        }
        let key = Arc::clone(&self.key);
        // 重试共享请求 ID，每次失败都要换版本，避免并发成功误清后一次计数
        let version = Uuid::now_v7();
        let store = Arc::clone(&self.store);
        let limits = self.limits;
        self.last_failure = Some(version);
        Some(Box::pin(async move {
            match bounded(store.failure(&key, version, limits)).await {
                Ok(Ok(frozen)) => frozen,
                _ => {
                    tracing::warn!("session protection feedback was not persisted");
                    false
                }
            }
        }))
    }

    pub(super) async fn success(&mut self) {
        if let Some(version) = self.last_failure.take()
            && !matches!(
                bounded(self.store.success(&self.key, version)).await,
                Ok(Ok(()))
            )
        {
            tracing::warn!("session protection feedback could not be cleared");
        }
    }
}
