//! 互联请求的运行期节流、取消恢复与结果提交，协议判断留在 Admin

use super::{PeerInfoService, accounts::store_error, quota, snapshot};
use crate::{
    model::{problem::AccountError, provider_credentials::ProviderQuota},
    ports::{
        peer::PeerFetchFailure,
        provider::{ProviderAdminError, ProviderAdminErrorKind},
    },
};
use gateway_core::account::{
    OpaqueProviderData, ProviderAccountId, QuotaObservation, QuotaState, QuotaWriteOutcome,
    UpstreamConnection, UpstreamInfoFailure,
};
use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::time::Instant;

pub(super) struct RefreshState {
    connection: UpstreamConnection,
    next_attempt: Instant,
    manual_after: Instant,
    last_error: Option<UpstreamInfoFailure>,
}

impl PeerInfoService {
    fn refresh_state(
        &self,
        connection: &UpstreamConnection,
    ) -> Arc<tokio::sync::Mutex<RefreshState>> {
        self.attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(connection.account_id.clone())
            .or_insert_with(|| {
                Arc::new(tokio::sync::Mutex::new(RefreshState {
                    connection: connection.clone(),
                    next_attempt: Instant::now(),
                    manual_after: Instant::now(),
                    last_error: None,
                }))
            })
            .clone()
    }

    pub(super) fn retry_ready(&self, connection: &UpstreamConnection) -> bool {
        let attempts = self
            .attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        attempts.get(&connection.account_id).is_none_or(|slot| {
            slot.try_lock().is_ok_and(|state| {
                state.connection != *connection || Instant::now() >= state.next_attempt
            })
        })
    }

    pub(super) fn last_error(
        &self,
        connection: &UpstreamConnection,
    ) -> Option<UpstreamInfoFailure> {
        let state = self
            .attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&connection.account_id)?
            .clone();
        state
            .try_lock()
            .ok()
            .filter(|state| state.connection == *connection)
            .and_then(|state| state.last_error)
    }

    pub(crate) async fn refresh(
        &self,
        id: &ProviderAccountId,
        manual: bool,
    ) -> Result<ProviderQuota, ProviderAdminError> {
        // 首查、手动与周期刷新共享容量；排队后再读凭据，避免使用等待期间失效的连接
        let _permit = self
            .refresh_slots
            .acquire()
            .await
            .map_err(|_| ProviderAdminError::new(ProviderAdminErrorKind::Unavailable))?;
        let loaded = self
            .accounts
            .load_current_credential(id)
            .await
            .map_err(store_error)?;
        let connection = UpstreamConnection::for_account(&loaded.account);
        if !loaded.account.effectively_enabled() {
            return Err(ProviderAdminError::new(ProviderAdminErrorKind::Conflict));
        }
        let authentication = self
            .connection(&loaded)
            .ok_or_else(|| ProviderAdminError::new(ProviderAdminErrorKind::Unsupported))?;
        let slot = self.refresh_state(&connection);
        let mut state = slot.lock().await;
        if !manual && self.unsupported(&connection)
            || state.connection == connection
                && Instant::now()
                    < if manual {
                        state.manual_after
                    } else {
                        state.next_attempt
                    }
        {
            let error = state.last_error;
            drop(state);
            if let Some(error) = error.and_then(refresh_error) {
                return Err(error);
            }
            return self
                .read_quota(id)
                .await
                .map_err(store_error)
                .map(Option::unwrap_or_default);
        }
        if state.connection != connection {
            state.last_error = None;
        }
        state.connection = connection.clone();
        state.next_attempt = Instant::now() + Duration::from_secs(30);
        state.manual_after = state.next_attempt;
        let started_at = SystemTime::now();
        let (result, retry_after) =
            match self.transport.fetch(&loaded.account, &authentication).await {
                Ok(bytes) => (snapshot::parse(&bytes, SystemTime::now()), Duration::ZERO),
                Err(failure) => {
                    let (kind, delay) = classify_failure(failure);
                    (Err(kind), delay)
                }
            };
        let now = SystemTime::now();
        let failure = result.as_ref().err().copied();
        let min_delay = Duration::from_secs(15);
        let delay = match failure {
            None => min_delay,
            Some(UpstreamInfoFailure::Unauthorized | UpstreamInfoFailure::SharingDisabled) => {
                Duration::from_secs(1800)
            }
            Some(_) => Duration::from_secs(30),
        }
        .max(retry_after);
        state.next_attempt = Instant::now() + delay;
        // 管理员修复授权后可主动复核，不继承自动重试的长退避，仍遵守上游限流
        state.manual_after = Instant::now() + min_delay.max(retry_after);
        state.last_error = failure;
        let document = match result {
            Ok(document) => Some(document),
            Err(UpstreamInfoFailure::Unsupported) => Some(snapshot::unsupported(&connection)),
            Err(error @ UpstreamInfoFailure::SharingDisabled) => {
                Some(snapshot::unavailable(&connection, error))
            }
            Err(error @ UpstreamInfoFailure::Unauthorized) => {
                let discovered = self
                    .read_summary(id)
                    .await
                    .map_err(store_error)?
                    .and_then(|quota| quota.upstream)
                    .is_some_and(|info| {
                        info.connection_revision == connection.revision && info.discovered
                    });
                // 首次探测失败不能证明对方是互联节点；已确认的连接只留下无共享内容的识别记录
                Some(if discovered {
                    snapshot::unavailable(&connection, error)
                } else {
                    OpaqueProviderData::new(Default::default())
                })
            }
            Err(_) => None,
        };
        if let Some(document) = document {
            let access = snapshot::decode(&document)
                .and_then(|peer| quota::observe(&peer, started_at, now))
                .unwrap_or(QuotaState::unknown());
            let observation = QuotaObservation {
                merge_base: None,
                quota_pause: None,
                expected_connection: Some(connection.clone()),
                account_id: id.clone(),
                expected_revision: connection.credential_revision,
                quota: document,
                plan_type: None,
                observed_at: started_at,
                state: access,
            };
            if self
                .accounts
                .compare_and_swap_quota(observation)
                .await
                .map_err(store_error)?
                == QuotaWriteOutcome::Conflict
            {
                return Err(ProviderAdminError::new(ProviderAdminErrorKind::Conflict));
            }
            // 与列表 hydration 串行，避免本地缓存发布旧版本覆盖新版本
            let _refresh = self.cache_refresh.lock().await;
            let observations = self
                .accounts
                .get_quotas(std::slice::from_ref(id))
                .await
                .map_err(store_error)?;
            self.cache(
                &connection,
                observations.iter().find(|observation| {
                    observation.expected_revision == connection.credential_revision
                }),
            );
        }
        drop(state);
        // 不支持协议是正常发现结果，管理端保留分类，后台不重复报警
        if let Some(error) = failure.and_then(refresh_error) {
            return Err(error);
        }
        self.read_quota(id)
            .await
            .map_err(store_error)
            .map(Option::unwrap_or_default)
    }
}

fn classify_failure(failure: PeerFetchFailure) -> (UpstreamInfoFailure, Duration) {
    match failure {
        PeerFetchFailure::Unavailable => (UpstreamInfoFailure::Unavailable, Duration::ZERO),
        PeerFetchFailure::ResponseTooLarge => {
            (UpstreamInfoFailure::InvalidResponse, Duration::ZERO)
        }
        PeerFetchFailure::Http {
            status,
            retry_after,
            body,
        } => {
            let kind = match status {
                // 普通 403 只说明本次失权，明确关闭共享才撤销互联身份
                403 if sharing_disabled(&body) => UpstreamInfoFailure::SharingDisabled,
                401 | 403 => UpstreamInfoFailure::Unauthorized,
                404 | 405 | 501 => UpstreamInfoFailure::Unsupported,
                429 => UpstreamInfoFailure::RateLimited,
                _ => UpstreamInfoFailure::Unavailable,
            };
            (
                kind,
                retry_after
                    .unwrap_or_default()
                    .min(Duration::from_secs(24 * 60 * 60)),
            )
        }
    }
}

fn sharing_disabled(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body).is_ok_and(|value| {
        value
            .pointer("/error/code")
            .and_then(serde_json::Value::as_str)
            == Some(gateway_protocol::peer::SHARING_DISABLED_CODE)
    })
}

fn refresh_error(error: UpstreamInfoFailure) -> Option<ProviderAdminError> {
    let problem = match error {
        UpstreamInfoFailure::Unauthorized => AccountError::PeerReadDenied,
        UpstreamInfoFailure::Unsupported | UpstreamInfoFailure::SharingDisabled => return None,
        UpstreamInfoFailure::RateLimited => AccountError::PeerRateLimited,
        UpstreamInfoFailure::InvalidResponse => AccountError::PeerResponseInvalid,
        UpstreamInfoFailure::Unavailable => AccountError::PeerUnavailable,
    };
    Some(ProviderAdminError::new(ProviderAdminErrorKind::BadGateway).with_problem(problem))
}
