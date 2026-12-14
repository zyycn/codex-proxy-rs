//! OpenAI 请求结束后的账号状态、会话排除与 Cookie 回写

use std::time::{Duration, SystemTime};

use gateway_core::account::{
    AccountErrorReason, CredentialRevision, CredentialState, ProviderAccount, ProviderAccountId,
    QuotaEvidence, QuotaState,
};
use gateway_core::error::ErrorSource;
use gateway_core::provider_ports::{
    ProviderLeaseAcquisition, ProviderLeaseGuard, ProviderLeaseRequest,
    ProviderRefreshLeaseRequest, ProviderScopedCooldown, ProviderStoreError,
};
use secrecy::ExposeSecret;
use url::Url;

use super::{
    CYBER_POLICY_TIMEOUT, CodexCredentialSelector, CodexCyberPolicyScope, CredentialSelectionError,
    MAX_ACCOUNT_SNAPSHOT_RETRIES,
};
use crate::credential::codec::CodexRuntimeAuthentication;
use crate::credential::recovery_feedback::RecoveryFeedback;
use crate::credential::refresh::refresh_recovery_deadline;
use crate::credential::repository::{CookieDataUpdate, CredentialRepositoryError};
use crate::credential::types::{
    CODEX_AUTHENTICATION_KIND_OAUTH, CodexCookie, CodexCookieCaptureOutcome,
};

const CYBER_POLICY_SESSION_TTL: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexAccountFailure {
    /// Access token 已被上游明确判定为过期或失效
    CredentialExpired,
    /// 账号需要完成身份验证后才能继续使用
    IdentityVerificationRequired,
    /// 账号、workspace 或 organization 已被封禁或停用
    Banned,
    /// 账号信用额度已耗尽
    QuotaExhausted,
    /// 当前凭据被上游支出上限拒绝，其他凭据的归属未知
    SpendLimitExceeded,
    /// 当前用量窗口已耗尽；到重置时间后可自动恢复
    UsageLimitExhausted {
        /// 上游返回的窗口绝对重置时刻
        reset_at: Option<SystemTime>,
        /// 上游明确指出的通用窗口时长
        window_minutes: Option<u16>,
    },
    /// 账号触发临时用量限制
    RateLimited {
        /// 上游明确返回的最短冷却时长
        retry_after: Option<Duration>,
    },
    /// Cloudflare challenge 要求账号进入递增冷却
    CloudflareChallenge {
        /// 上游明确返回的最短冷却时长
        retry_after: Option<Duration>,
    },
    /// Cloudflare 对当前上游路径返回空 404
    CloudflarePathBlocked,
}

#[derive(Debug, Clone, Copy)]
enum CookieRecovery {
    ExpireAt(SystemTime),
    Clear,
}

impl CodexCredentialSelector {
    pub(crate) async fn record_model_cooldown(
        &self,
        cooldown: ProviderScopedCooldown,
    ) -> Result<(), ProviderStoreError> {
        self.cooldowns.put_scoped_if_later(cooldown).await?;
        Ok(())
    }

    pub(crate) async fn record_cyber_policy_failure(
        &self,
        scope: Option<&CodexCyberPolicyScope>,
        account: &ProviderAccount,
    ) {
        let Some(scope) = scope else {
            return;
        };
        match tokio::time::timeout(
            CYBER_POLICY_TIMEOUT,
            self.session_exclusions.record_failure(
                &self.provider_kind,
                &scope.key,
                account.id(),
                CYBER_POLICY_SESSION_TTL,
            ),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(
                    account_id = %account.id(),
                    error = %error,
                    "OpenAI cyber policy exclusion write failed open"
                );
            }
            Err(_) => {
                tracing::warn!(
                    account_id = %account.id(),
                    timeout_ms = CYBER_POLICY_TIMEOUT.as_millis(),
                    "OpenAI cyber policy exclusion write timed out"
                );
            }
        }
    }

    pub(crate) async fn observe_cyber_policy_success(&self, scope: Option<&CodexCyberPolicyScope>) {
        let Some(scope) = scope.filter(|scope| scope.state.is_some()) else {
            return;
        };
        let Some(state) = scope.state.as_ref() else {
            return;
        };
        match tokio::time::timeout(
            CYBER_POLICY_TIMEOUT,
            self.session_exclusions
                .clear(&self.provider_kind, &scope.key, state.revision()),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(error = %error, "OpenAI cyber policy exclusion clear failed open");
            }
            Err(_) => {
                tracing::warn!(
                    timeout_ms = CYBER_POLICY_TIMEOUT.as_millis(),
                    "OpenAI cyber policy exclusion clear timed out"
                );
            }
        }
    }

    pub async fn record_failure(
        &self,
        account: &ProviderAccount,
        authentication: &CodexRuntimeAuthentication,
        failure: CodexAccountFailure,
        message: Option<String>,
    ) -> Result<(), CredentialSelectionError> {
        let now = SystemTime::now();
        let message = message.filter(|value| !value.trim().is_empty());
        match failure {
            CodexAccountFailure::CredentialExpired => {
                self.record_credential_expiry(account, authentication, now, message)
                    .await
            }
            CodexAccountFailure::IdentityVerificationRequired => {
                self.apply_credential_state(
                    account,
                    CredentialState::Invalid,
                    AccountErrorReason::AccountUnverified,
                    now,
                    message,
                )
                .await
            }
            CodexAccountFailure::Banned => {
                self.apply_credential_state(
                    account,
                    CredentialState::Banned,
                    AccountErrorReason::AccountBanned,
                    now,
                    message,
                )
                .await
            }
            CodexAccountFailure::QuotaExhausted => self
                .quota
                .record_confirmed_exhaustion(
                    account,
                    QuotaState::exhausted(QuotaEvidence::PaymentRequired, now, None),
                )
                .await
                .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source))),
            CodexAccountFailure::SpendLimitExceeded => self
                .quota
                .record_confirmed_exhaustion(
                    account,
                    QuotaState::exhausted(QuotaEvidence::ProviderDenied, now, None),
                )
                .await
                .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source))),
            CodexAccountFailure::UsageLimitExhausted {
                reset_at,
                window_minutes,
            } => self
                .quota
                .record_confirmed_exhaustion(
                    account,
                    QuotaState::exhausted(QuotaEvidence::UsageLimitReached, now, reset_at)
                        .with_limit_window_minutes(window_minutes),
                )
                .await
                .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source))),
            // 429：临时限流只写运行时冷却，不改变凭据或额度事实
            CodexAccountFailure::RateLimited { retry_after } => {
                self.quota
                    .apply_rate_limit_429(account, retry_after, now)
                    .await
                    .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source)))?;
                Ok(())
            }
            // Cloudflare 挑战：内存退避表（记录风险计数），不写账号事实
            CodexAccountFailure::CloudflareChallenge { retry_after } => {
                let delay = self
                    .feedback()
                    .challenge_delay(account.id(), now, retry_after);
                let recovery = now
                    .checked_add(delay)
                    .map_or(CookieRecovery::Clear, CookieRecovery::ExpireAt);
                self.apply_cookie_recovery(account, recovery).await?;
                Ok(())
            }
            // Cloudflare 路径被封：连续超阈值才置 Invalid；否则内存退避
            CodexAccountFailure::CloudflarePathBlocked => {
                if self.feedback().path_block_reached_limit(account.id(), now) {
                    self.apply_credential_state(
                        account,
                        CredentialState::Invalid,
                        AccountErrorReason::CredentialInvalid,
                        now,
                        message,
                    )
                    .await?;
                }
                self.apply_cookie_recovery(account, CookieRecovery::Clear)
                    .await?;
                Ok(())
            }
        }
    }

    async fn record_credential_expiry(
        &self,
        sent: &ProviderAccount,
        authentication: &CodexRuntimeAuthentication,
        now: SystemTime,
        message: Option<String>,
    ) -> Result<(), CredentialSelectionError> {
        // 空闲时保持到期写入与恢复标记先于 RT exchange；租约忙也不能丢弃 401
        let _guard = if sent.has_refresh_token() && authentication.oauth().is_some() {
            self.credential_mutation_guard(sent).await?
        } else {
            None
        };
        let mut account = std::borrow::Cow::Borrowed(sent);
        for _ in 0..=MAX_ACCOUNT_SNAPSHOT_RETRIES {
            match self
                .apply_credential_expiry(&account, now, message.clone())
                .await
            {
                Ok(true) => return Ok(()),
                Ok(false) | Err(CredentialSelectionError::RevisionConflict(_)) => (),
                Err(error) => return Err(error),
            }
            // Cookie CAS 保留到期时间；若它先推进版本，只对仍是出站 AT 的新快照重试
            let Some(latest) = self
                .current_account_for_token(sent.id(), authentication)
                .await?
            else {
                return Ok(());
            };
            if latest.revision() == account.revision() {
                return Ok(());
            }
            account = std::borrow::Cow::Owned(latest);
        }
        Err(CredentialRepositoryError::RevisionConflict(None).into())
    }

    async fn apply_credential_expiry(
        &self,
        account: &ProviderAccount,
        now: SystemTime,
        message: Option<String>,
    ) -> Result<bool, CredentialSelectionError> {
        let expires_at = account.access_token_expires_at().filter(|_| {
            account.authentication_kind() == CODEX_AUTHENTICATION_KIND_OAUTH
                && account.has_refresh_token()
        });
        let pending_refresh =
            expires_at.and_then(|_| self.feedback().pending_refresh(account.id(), now));
        if expires_at.is_some_and(|expiry| expiry > now)
            && pending_refresh.is_none_or(|rejected| rejected >= account.revision())
        {
            // 资源服务拒绝未到期的访问令牌不能证明 refresh token 失效
            // 让访问令牌到期并交给 OAuth 续期，条件写入不影响已轮换的凭据
            let expired = self
                .repository
                .store()
                .expire_access_token(account, now)
                .await
                .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source)))?;
            if !expired {
                return Ok(false);
            }
            self.feedback()
                .record_rejection(account.id(), account.revision(), now);
            tracing::info!(
                account_id = %account.id(),
                "OpenAI access token rejected before expiry; deferring to OAuth refresh"
            );
            return Ok(true);
        }
        let state = if expires_at.is_some_and(|expiry| expiry <= now)
            && refresh_recovery_deadline(expires_at).is_some_and(|deadline| deadline > now)
        {
            tracing::info!(
                account_id = %account.id(),
                access_token_expires_at = ?expires_at
                    .map(chrono::DateTime::<chrono::Utc>::from),
                recovery_deadline = ?refresh_recovery_deadline(expires_at)
                    .map(chrono::DateTime::<chrono::Utc>::from),
                "OpenAI access token expired; retaining account for bounded OAuth refresh recovery"
            );
            CredentialState::Ready
        } else {
            CredentialState::Expired
        };
        self.apply_credential_state(
            account,
            state,
            AccountErrorReason::AccessTokenExpired,
            now,
            message,
        )
        .await?;
        if let Some(rejected) = pending_refresh {
            self.feedback()
                .record_rejection(account.id(), rejected, now);
        }
        Ok(true)
    }

    async fn apply_credential_state(
        &self,
        account: &ProviderAccount,
        credential_state: CredentialState,
        error_reason: AccountErrorReason,
        observed_at: SystemTime,
        message: Option<String>,
    ) -> Result<(), CredentialSelectionError> {
        self.repository
            .apply_state_with_reason(
                account,
                credential_state,
                observed_at,
                Some(error_reason),
                message,
            )
            .await?;
        Ok(())
    }

    pub async fn record_success(
        &self,
        account: &ProviderAccount,
        sent_revision: CredentialRevision,
        authentication: &CodexRuntimeAuthentication,
    ) {
        let boundary = self
            .feedback()
            .success_boundary(account.id(), SystemTime::now());
        let Ok(current) = self.current_account(account.id()).await else {
            return;
        };
        if current.provider() != &self.provider_kind || !current.enabled() {
            return;
        }
        let same_revision = current.revision() == account.revision();
        if same_revision {
            self.restore_recoverable_account_state(&current).await;
        }
        let Some(through) = boundary else {
            return;
        };
        // Cookie 也会推进版本；版本不同时，只有出站 AT 仍在使用才承认这次成功
        if !same_revision
            && !matches!(
                self.current_account_for_token(account.id(), authentication)
                    .await,
                Ok(Some(_))
            )
        {
            return;
        }
        self.feedback()
            .confirm_success(account.id(), through, sent_revision);
    }

    async fn current_account_for_token(
        &self,
        account_id: &ProviderAccountId,
        authentication: &CodexRuntimeAuthentication,
    ) -> Result<Option<ProviderAccount>, CredentialSelectionError> {
        let Some(sent) = authentication.oauth() else {
            return Ok(None);
        };
        let loaded = self
            .repository
            .store()
            .load_current_credential(account_id)
            .await
            .map_err(|error| CredentialSelectionError::Store(ErrorSource::new(error)))?;
        let runtime = self.repository.decode_runtime_credential(&loaded)?;
        Ok((loaded.account.enabled()
            && runtime.authentication.oauth().is_some_and(|oauth| {
                oauth.access_token.expose_secret() == sent.access_token.expose_secret()
            }))
        .then_some(loaded.account))
    }

    async fn restore_recoverable_account_state(&self, current: &ProviderAccount) {
        let observed_at = SystemTime::now();
        if current.credential_state() != CredentialState::Ready
            && let Err(error) = self
                .repository
                .apply_state(current, CredentialState::Ready, observed_at)
                .await
        {
            tracing::warn!(
                account_id = %current.id(),
                error = %error,
                "OpenAI credential recovery after successful upstream response failed"
            );
        }
        if let Err(error) = self
            .quota
            .record_successful_inference(current, observed_at)
            .await
        {
            tracing::warn!(
                account_id = %current.id(),
                error = %error,
                "OpenAI quota recovery after successful upstream response failed"
            );
        }
    }

    pub async fn current_account(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<ProviderAccount, CredentialSelectionError> {
        self.repository
            .store()
            .get_account(account_id)
            .await
            .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source)))?
            .ok_or(CredentialSelectionError::InvalidCredential(None))
    }

    pub async fn capture_response_cookies(
        &self,
        account: &ProviderAccount,
        response_origin: &Url,
        headers: &[String],
    ) -> Result<CodexCookieCaptureOutcome, CredentialSelectionError> {
        if account.authentication_kind() != CODEX_AUTHENTICATION_KIND_OAUTH {
            return Ok(CodexCookieCaptureOutcome {
                credential_revision: None,
                rejected: headers.len(),
            });
        }
        let parsed = self.cookie_policy.parse_response_headers(
            account.id().as_str(),
            account.revision().get(),
            response_origin,
            headers,
            chrono::Utc::now(),
        );
        if parsed.inputs.is_empty() {
            return Ok(CodexCookieCaptureOutcome {
                credential_revision: None,
                rejected: parsed.rejected,
            });
        }
        let Some(_guard) = self.credential_mutation_guard(account).await? else {
            // 刷新正在交换或提交 token，跳过可由后续响应再次捕获的 Cookie
            return Ok(CodexCookieCaptureOutcome {
                credential_revision: None,
                rejected: parsed.rejected,
            });
        };
        let mut data = self.repository.cookie_data(account).await?;
        let Some(cookies) = data.cookies_mut() else {
            return Ok(CodexCookieCaptureOutcome {
                credential_revision: None,
                rejected: headers.len(),
            });
        };
        for input in parsed.inputs {
            let scope = self.cookie_policy.validate_capture(
                &input.response_origin,
                input.domain_attribute.as_deref(),
                &input.name,
                &input.path,
            )?;
            cookies.retain(|cookie| {
                !(cookie.name == input.name
                    && cookie.domain == scope.domain
                    && cookie.path == input.path)
            });
            if !input.delete {
                cookies.push(CodexCookie {
                    name: input.name,
                    value: input.value.expose_secret().to_owned(),
                    domain: scope.domain,
                    path: input.path,
                    host_only: scope.host_only,
                    secure: input.secure,
                    expires_at: input.expires_at,
                });
            }
        }
        let revision = self.persist_cookie_data(data).await?;
        Ok(CodexCookieCaptureOutcome {
            credential_revision: Some(revision.get()),
            rejected: parsed.rejected,
        })
    }

    async fn persist_cookie_data(
        &self,
        data: CookieDataUpdate<'_>,
    ) -> Result<CredentialRevision, CredentialSelectionError> {
        let publication = self
            .catalog
            .begin_cookie_update(data.account())
            .map_err(|e| CredentialSelectionError::Store(ErrorSource::new(e)))?;
        let outcome = self.repository.compare_and_swap_cookie_data(data).await?;
        publication.committed(outcome);
        Ok(outcome.revision)
    }

    fn feedback(&self) -> std::sync::MutexGuard<'_, RecoveryFeedback> {
        self.recovery_feedback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Cookie 写回不能推进正在交换 RT 的凭据版本
    async fn credential_mutation_guard(
        &self,
        account: &ProviderAccount,
    ) -> Result<Option<Box<dyn ProviderLeaseGuard>>, CredentialSelectionError> {
        match self
            .leases
            .try_acquire(ProviderLeaseRequest::Refresh(
                ProviderRefreshLeaseRequest::new(account.id().clone(), account.revision()),
            ))
            .await
            .map_err(|source| CredentialSelectionError::Store(ErrorSource::new(source)))?
        {
            ProviderLeaseAcquisition::Acquired(guard) => Ok(Some(guard)),
            ProviderLeaseAcquisition::Busy { .. } => Ok(None),
        }
    }

    async fn apply_cookie_recovery(
        &self,
        account: &ProviderAccount,
        recovery: CookieRecovery,
    ) -> Result<(), CredentialSelectionError> {
        let Some(_guard) = self.credential_mutation_guard(account).await? else {
            return Ok(());
        };
        let mut data = self.repository.cookie_data(account).await?;
        let Some(cookies) = data.cookies_mut() else {
            return Ok(());
        };
        if cookies.is_empty() {
            return Ok(());
        }
        match recovery {
            CookieRecovery::ExpireAt(expires_at) => {
                let expires_at = chrono::DateTime::<chrono::Utc>::from(expires_at);
                for cookie in cookies {
                    cookie.expires_at = Some(
                        cookie
                            .expires_at
                            .map_or(expires_at, |current| current.min(expires_at)),
                    );
                }
            }
            CookieRecovery::Clear => cookies.clear(),
        }
        self.persist_cookie_data(data).await?;
        Ok(())
    }
}
