//! OAuth 账号的 Cloudflare Cookie 快照、条件更新和挑战恢复

use std::time::{Duration, SystemTime};

use chrono::{DateTime, TimeDelta, Utc};
use gateway_core::account::{MAX_SESSION_AFFINITY_TTL_HOURS, ProviderAccount};
use gateway_core::provider_ports::{
    ProviderSessionAffinityKey, ProviderStoreError, ResourceUpdate,
};

use super::CodexCredentialSelector;
use crate::credential::cookie::{MAX_COOKIES, MAX_SET_COOKIE_TOTAL_BYTES};
use crate::credential::{
    CODEX_AUTHENTICATION_KIND_OAUTH, CodexCookie, RuntimeCodexCookie, opaque_affinity_key,
};
use crate::request_identity::oauth_identity_key;

const MAX_WRITE_ATTEMPTS: u8 = 3;
const CACHE_TIMEOUT: Duration = Duration::from_millis(100);
const SESSION_LIFETIME: TimeDelta = TimeDelta::hours(24);
const MAX_LIFETIME: TimeDelta = TimeDelta::hours(MAX_SESSION_AFFINITY_TTL_HOURS as i64);

/// 请求入场时的原始值只用于条件写，不能从回放子集推断其他域和路径的状态
pub struct CloudflareCookieSnapshot {
    key: ProviderSessionAffinityKey,
    raw: Option<Vec<u8>>,
    cookies: Vec<CodexCookie>,
    // 挑战和路径封禁只影响本次请求实际回放的条目
    replayed: Vec<usize>,
}

pub(super) enum CookieUpdate<'a> {
    Response(&'a [CodexCookie]),
    ExpireAt(SystemTime),
    Clear,
}

impl CodexCredentialSelector {
    pub(super) async fn load_cloudflare_cookies(
        &self,
        account: &ProviderAccount,
    ) -> Option<CloudflareCookieSnapshot> {
        if account.authentication_kind() != CODEX_AUTHENTICATION_KIND_OAUTH {
            return None;
        }
        let key = opaque_affinity_key("cloudflare-cookies", &oauth_identity_key(account))?;
        cached(self.read_cloudflare_snapshot(key)).await
    }

    async fn read_cloudflare_snapshot(
        &self,
        key: ProviderSessionAffinityKey,
    ) -> Result<CloudflareCookieSnapshot, ProviderStoreError> {
        let raw = self
            .session_affinity
            .resources()
            .load_resource(&self.provider_kind, &key)
            .await?;
        let cookies = match &raw {
            None => Vec::new(),
            Some(bytes) => {
                let parsed = (bytes.len() <= MAX_SET_COOKIE_TOTAL_BYTES)
                    .then(|| serde_json::from_slice::<Vec<CodexCookie>>(bytes).ok())
                    .flatten()
                    .filter(|cookies| {
                        cookies.len() <= MAX_COOKIES
                            && cookies
                                .iter()
                                .all(|cookie| self.cookie_policy.accepts_cached_cookie(cookie))
                    });
                parsed.ok_or_else(|| {
                    ProviderStoreError::new(
                        gateway_core::provider_ports::ProviderStoreErrorKind::InvalidData,
                        "decode Cloudflare cookies",
                    )
                })?
            }
        };
        Ok(CloudflareCookieSnapshot {
            key,
            raw,
            cookies,
            replayed: Vec::new(),
        })
    }

    pub(super) async fn update_cloudflare_cookies(
        &self,
        sent: Option<&CloudflareCookieSnapshot>,
        update: CookieUpdate<'_>,
    ) {
        let Some(sent) = sent else { return };
        cached(async {
            let mut latest;
            let mut current = sent;
            // 竞争时只合并原快照中未变的条目，迟到响应不能覆盖其他请求的新值
            for attempt in 1..=MAX_WRITE_ATTEMPTS {
                if self
                    .write_cloudflare_snapshot(sent, current, &update)
                    .await?
                {
                    return Ok(());
                }
                if attempt == MAX_WRITE_ATTEMPTS {
                    break;
                }
                latest = self.read_cloudflare_snapshot(sent.key.clone()).await?;
                current = &latest;
            }
            tracing::debug!("Skipped contested OpenAI Cloudflare cookie update");
            Ok(())
        })
        .await;
    }

    async fn write_cloudflare_snapshot(
        &self,
        sent: &CloudflareCookieSnapshot,
        current: &CloudflareCookieSnapshot,
        update: &CookieUpdate<'_>,
    ) -> Result<bool, ProviderStoreError> {
        let now = Utc::now();
        let mut cookies = current.cookies.clone();
        match update {
            CookieUpdate::Response(inputs) => {
                for input in *inputs {
                    if current.entry(input) != sent.entry(input) {
                        continue;
                    }
                    let mut cookie = input.clone();
                    let expires = cookie.expires_at.unwrap_or(now + SESSION_LIFETIME);
                    cookie.expires_at = Some(expires.min(now + MAX_LIFETIME));
                    cookie.apply_to(&mut cookies, now);
                }
            }
            CookieUpdate::ExpireAt(deadline) => {
                let deadline = DateTime::<Utc>::from(*deadline);
                for cookie in &mut cookies {
                    if sent.was_replayed(cookie) {
                        cookie.expires_at = cookie.expires_at.map(|end| end.min(deadline));
                    }
                }
            }
            CookieUpdate::Clear => cookies.retain(|cookie| !sent.was_replayed(cookie)),
        }
        cookies.retain(|c| c.expires_at.is_some_and(|end| end > now));
        if cookies == current.cookies {
            return Ok(true);
        }
        let value;
        let operation =
            if let Some(last) = cookies.iter().filter_map(|cookie| cookie.expires_at).max() {
                let ttl = (last - now)
                    .to_std()
                    .unwrap_or_default()
                    .max(Duration::from_millis(1));
                value = serde_json::to_vec(&cookies).map_err(|_| {
                    ProviderStoreError::new(
                        gateway_core::provider_ports::ProviderStoreErrorKind::InvalidData,
                        "encode Cloudflare cookies",
                    )
                })?;
                if cookies.len() > MAX_COOKIES || value.len() > MAX_SET_COOKIE_TOTAL_BYTES {
                    tracing::warn!("Skipped oversized OpenAI Cloudflare cookie cache");
                    return Ok(true);
                }
                match &current.raw {
                    Some(expected) => ResourceUpdate::ReplaceWithTtl {
                        expected,
                        value: &value,
                        ttl,
                    },
                    None => ResourceUpdate::Create { value: &value, ttl },
                }
            } else if let Some(expected) = &current.raw {
                ResourceUpdate::Remove { expected }
            } else {
                return Ok(true);
            };
        self.session_affinity
            .resources()
            .update_resource(&self.provider_kind, &current.key, operation)
            .await
    }
}

impl CloudflareCookieSnapshot {
    pub(super) fn append_replay(
        &mut self,
        output: &mut Vec<RuntimeCodexCookie>,
        may_replay: impl Fn(&RuntimeCodexCookie) -> bool,
    ) {
        for (index, cookie) in self.cookies.iter().enumerate() {
            let runtime = RuntimeCodexCookie::from(cookie.clone());
            if may_replay(&runtime) {
                output.push(runtime);
                self.replayed.push(index);
            }
        }
    }

    fn was_replayed(&self, cookie: &CodexCookie) -> bool {
        self.replayed
            .iter()
            .any(|&index| self.cookies[index] == *cookie)
    }

    fn entry(&self, cookie: &CodexCookie) -> Option<&CodexCookie> {
        self.cookies.iter().find(|entry| entry.same_scope(cookie))
    }
}

// 缓存不可用时仍可使用 OAuth 凭据出站，读失败不能等同于空快照
async fn cached<T>(operation: impl Future<Output = Result<T, ProviderStoreError>>) -> Option<T> {
    tokio::select! {
        biased;
        result = operation => match result {
            Ok(value) => Some(value),
            Err(error) => {
                tracing::warn!(%error, "OpenAI Cloudflare cookie cache unavailable");
                None
            }
        },
        () = async { tokio::time::sleep(CACHE_TIMEOUT).await } => {
            tracing::warn!("OpenAI Cloudflare cookie cache timed out");
            None
        }
    }
}
