//! Provider 错误到管理合同的唯一映射

use crate::credential::{
    CodexCredentialAdminError, CodexCredentialCatalogError, CodexCredentialQuotaError,
    CodexOAuthAdminError, CodexProfileAvatarError, CodexProfileStatisticsError,
    CodexResetCreditsError,
};
use gateway_admin::model::problem::{AccountError, ProviderError};
use gateway_admin::ports::provider::{ProviderAdminError, ProviderAdminErrorKind};
use gateway_core::error::StoreErrorKind;

pub(super) fn provider_admin_error(kind: ProviderAdminErrorKind) -> ProviderAdminError {
    ProviderAdminError::new(kind)
}
pub(super) fn map_store_error(error: gateway_core::error::StoreError) -> ProviderAdminError {
    provider_admin_error(match error.kind() {
        StoreErrorKind::Conflict => ProviderAdminErrorKind::Conflict,
        StoreErrorKind::InvalidData | StoreErrorKind::InvalidState => {
            ProviderAdminErrorKind::NotFound
        }
        StoreErrorKind::Unavailable => ProviderAdminErrorKind::Unavailable,
        _ => ProviderAdminErrorKind::Internal,
    })
    .with_source(error)
}

pub(super) fn map_credential_admin_error(error: CodexCredentialAdminError) -> ProviderAdminError {
    use crate::credential::token_client::PersonalAccessTokenError;
    use CodexCredentialAdminError as Error;
    let upstream_message = error.upstream_message().map(ToOwned::to_owned);
    let problem = match error {
        Error::PersonalAccessToken(error) => match error {
            PersonalAccessTokenError::InvalidToken => ProviderError::InvalidPat,
            PersonalAccessTokenError::Rejected => ProviderError::PatRejected,
            PersonalAccessTokenError::Unavailable => ProviderError::PatUnavailable,
            PersonalAccessTokenError::InvalidResponse => ProviderError::InvalidPatProfile,
        },
        Error::InvalidInput => ProviderError::InvalidAccountData,
        Error::InvalidCredential => ProviderError::InvalidCredential,
        Error::MissingRefreshToken => ProviderError::MissingRefreshToken,
        Error::RefreshRejected { code, .. } => {
            match code.as_deref().map(str::to_ascii_lowercase).as_deref() {
                Some("refresh_token_expired") => ProviderError::RefreshTokenExpired,
                Some("refresh_token_reused") => ProviderError::RefreshTokenReused,
                Some("refresh_token_invalidated") => ProviderError::RefreshTokenRevoked,
                _ => ProviderError::RefreshTokenInvalid,
            }
        }
        Error::AccountBanned { .. } => ProviderError::AccountDisabled,
        Error::NotFound => return AccountError::NotFound.into(),
        Error::RefreshLeaseUnavailable => ProviderError::RefreshBusy,
        Error::RefreshUnavailable => ProviderError::RefreshUnavailable,
        Error::RefreshUpstream { status, code, .. } => {
            match code.as_deref().map(str::to_ascii_lowercase).as_deref() {
                // token_expired 也用于刷新校验失败，不据此断言具体到期原因
                Some("token_expired") => ProviderError::RefreshTokenUnusable,
                Some("invalid_grant") => ProviderError::RefreshGrantInvalid,
                _ => match status {
                    401 | 403 => ProviderError::RefreshRejected,
                    429 => ProviderError::RefreshRateLimited,
                    500..=599 => ProviderError::RefreshUpstreamError,
                    _ => ProviderError::RefreshFailed,
                },
            }
        }
        Error::RefreshAmbiguous { .. } => ProviderError::RefreshUnknown,
    };
    let error = ProviderAdminError::from(problem);
    match upstream_message {
        Some(message) => error.with_message(message),
        None => error,
    }
}

pub(super) const fn credential_admin_error_code(error: &CodexCredentialAdminError) -> &'static str {
    match error {
        CodexCredentialAdminError::PersonalAccessToken(_) => {
            "personal_access_token_validation_failed"
        }
        CodexCredentialAdminError::InvalidInput => "invalid_input",
        CodexCredentialAdminError::InvalidCredential => "invalid_credential",
        CodexCredentialAdminError::NotFound => "not_found",
        CodexCredentialAdminError::MissingRefreshToken => "missing_refresh_token",
        CodexCredentialAdminError::RefreshLeaseUnavailable => "refresh_lease_unavailable",
        CodexCredentialAdminError::RefreshRejected { .. } => "refresh_rejected",
        CodexCredentialAdminError::AccountBanned { .. } => "account_banned",
        CodexCredentialAdminError::RefreshUnavailable => "refresh_unavailable",
        CodexCredentialAdminError::RefreshUpstream { .. } => "refresh_upstream_failed",
        CodexCredentialAdminError::RefreshAmbiguous { .. } => "refresh_ambiguous",
    }
}

pub(super) const fn provider_admin_error_code(kind: ProviderAdminErrorKind) -> &'static str {
    match kind {
        ProviderAdminErrorKind::Invalid => "invalid",
        ProviderAdminErrorKind::Unsupported => "unsupported",
        ProviderAdminErrorKind::NotFound => "not_found",
        ProviderAdminErrorKind::Conflict => "conflict",
        ProviderAdminErrorKind::Ambiguous => "ambiguous",
        ProviderAdminErrorKind::Unavailable => "unavailable",
        ProviderAdminErrorKind::CredentialRefreshRequired => "credential_refresh_required",
        ProviderAdminErrorKind::BadGateway => "bad_gateway",
        ProviderAdminErrorKind::Internal => "internal",
    }
}

pub(super) fn log_import_failure(stage: &'static str, error: &'static str) {
    tracing::warn!(
        import_stage = stage,
        import_error = error,
        "OpenAI credential import preparation failed"
    );
}

pub(super) fn map_oauth_error(error: CodexOAuthAdminError) -> ProviderAdminError {
    use crate::credential::token_client::AuthorizationCodeExchangeError as Exchange;
    use CodexOAuthAdminError as Error;
    let problem = match &error {
        Error::InvalidInput => ProviderError::InvalidAuthInput,
        Error::CallbackRejected => ProviderError::AuthCallbackRejected,
        Error::TokenRejected | Error::Exchange(Exchange::Rejected) => {
            ProviderError::AuthCodeRejected
        }
        Error::Credential => ProviderError::AuthCredentialInvalid,
        Error::NotFound | Error::FlowExpired => ProviderError::AuthExpired,
        Error::Conflict => ProviderError::AuthConflict,
        Error::Exchange(Exchange::Ambiguous { .. }) => ProviderError::AuthUnknown,
        Error::Exchange(Exchange::Connection {
            timed_out: true, ..
        }) => ProviderError::AuthTimeout,
        Error::Exchange(Exchange::Connection {
            timed_out: false, ..
        }) => ProviderError::AuthConnectFailed,
        Error::Exchange(Exchange::Unavailable) => ProviderError::AuthUnavailable,
        Error::StorageUnavailable => ProviderError::AuthStoreUnavailable,
        Error::Profile(_) => ProviderError::AuthProfileUnavailable,
    };
    ProviderAdminError::from(problem).with_source(error)
}

pub(super) const fn oauth_error_code(error: &CodexOAuthAdminError) -> &'static str {
    use crate::credential::token_client::AuthorizationCodeExchangeError as Exchange;
    match error {
        CodexOAuthAdminError::InvalidInput => "invalid_input",
        CodexOAuthAdminError::NotFound => "not_found",
        CodexOAuthAdminError::Conflict => "conflict",
        CodexOAuthAdminError::FlowExpired => "flow_expired",
        CodexOAuthAdminError::CallbackRejected => "callback_rejected",
        CodexOAuthAdminError::TokenRejected
        | CodexOAuthAdminError::Exchange(Exchange::Rejected) => "token_rejected",
        CodexOAuthAdminError::Exchange(Exchange::Unavailable) => "upstream_unavailable",
        CodexOAuthAdminError::Exchange(Exchange::Connection {
            timed_out: true, ..
        }) => "connect_timeout",
        CodexOAuthAdminError::Exchange(Exchange::Connection {
            timed_out: false, ..
        }) => "connect_failed",
        CodexOAuthAdminError::Exchange(Exchange::Ambiguous { .. }) => "ambiguous",
        CodexOAuthAdminError::StorageUnavailable => "storage_unavailable",
        CodexOAuthAdminError::Profile(_) => "profile_unavailable",
        CodexOAuthAdminError::Credential => "credential",
    }
}

pub(super) fn map_quota_error(error: CodexCredentialQuotaError) -> ProviderAdminError {
    use CodexCredentialQuotaError as Error;
    let problem = match error {
        Error::Profile(source) => {
            return ProviderAdminError::from(ProviderError::ProfileUnavailable).with_source(source);
        }
        Error::InvalidCredentialData => ProviderError::InvalidQuotaData,
        Error::NotFound => return AccountError::NotFound.into(),
        Error::RevisionConflict => ProviderError::CredentialsChanged,
        Error::CredentialRefreshRequired => ProviderError::TokenRefreshRequired,
        Error::Repository(_) | Error::Store { .. } => ProviderError::QuotaUnavailable,
        Error::Upstream {
            status,
            code,
            detail,
        } => {
            // 公开提示只使用已知状态和错误码，原始上游材料留在内部诊断
            let problem = match (status, code.as_deref()) {
                (Some(401), Some("token_revoked")) => ProviderError::AccessTokenRevoked,
                (Some(401), _) => ProviderError::AccountAuthFailed,
                (Some(403), _) => ProviderError::QuotaDenied,
                (Some(429), _) => ProviderError::QuotaRateLimited,
                (Some(500..=599), _) => ProviderError::QuotaUpstreamError,
                _ => ProviderError::QuotaFailed,
            };
            return ProviderAdminError::from(problem).with_message(format!(
                "OpenAI 额度查询失败：上游 HTTP {status:?}，code = {code:?}：{detail}"
            ));
        }
    };
    problem.into()
}

pub(super) fn map_profile_statistics_error(
    error: CodexProfileStatisticsError,
) -> ProviderAdminError {
    use CodexProfileStatisticsError as Error;

    match error {
        Error::UnsupportedAuthentication => {
            provider_admin_error(ProviderAdminErrorKind::Unsupported)
        }
        Error::ProxyBindingChanged => ProviderError::ProxyChanged.into(),
        Error::AccountChanged => ProviderError::AccountChanged.into(),
        Error::InvalidCredentialData => provider_admin_error(ProviderAdminErrorKind::Invalid),
        Error::NotFound => provider_admin_error(ProviderAdminErrorKind::NotFound),
        Error::Store { .. } | Error::TransportUnavailable => {
            provider_admin_error(ProviderAdminErrorKind::Unavailable)
        }
        Error::CredentialRefreshRequired { upstream_body } => {
            let mut error = provider_admin_error(ProviderAdminErrorKind::CredentialRefreshRequired)
                .with_problem(ProviderError::TokenRefreshRequired);
            if let Some(body) = upstream_body {
                error = error.with_message(format!(
                    "OpenAI profile-statistics upstream returned HTTP 401: {}",
                    bounded_upstream_body(&body)
                ));
            }
            error
        }
        Error::Upstream {
            status,
            body,
            retry_after_seconds,
        } => {
            let retry_after = retry_after_seconds
                .map(|seconds| format!("; retry-after={seconds}s"))
                .unwrap_or_default();
            ProviderAdminError::from(ProviderError::ProfileQueryFailed).with_message(format!(
                "OpenAI profile-statistics upstream returned HTTP {status}{retry_after}: {}",
                bounded_upstream_body(&body)
            ))
        }
    }
}

pub(super) fn map_profile_avatar_error(error: CodexProfileAvatarError) -> ProviderAdminError {
    match error {
        CodexProfileAvatarError::ProfileStatistics(error) => map_profile_statistics_error(error),
        CodexProfileAvatarError::Missing => provider_admin_error(ProviderAdminErrorKind::NotFound),
        CodexProfileAvatarError::InvalidSource | CodexProfileAvatarError::Upstream { .. } => {
            provider_admin_error(ProviderAdminErrorKind::BadGateway)
        }
        CodexProfileAvatarError::TransportUnavailable => {
            provider_admin_error(ProviderAdminErrorKind::Unavailable)
        }
    }
}

pub(super) fn map_reset_credits_error(error: CodexResetCreditsError) -> ProviderAdminError {
    use CodexResetCreditsError as Error;

    match error {
        Error::InvalidCredentialData => provider_admin_error(ProviderAdminErrorKind::Invalid),
        Error::NotFound => provider_admin_error(ProviderAdminErrorKind::NotFound),
        Error::Store { .. } | Error::TransportUnavailable => {
            provider_admin_error(ProviderAdminErrorKind::Unavailable)
        }
        Error::CredentialRefreshRequired { upstream_body } => {
            let mut error =
                provider_admin_error(ProviderAdminErrorKind::CredentialRefreshRequired);
            if let Some(body) = upstream_body {
                error = error.with_message(format!(
                    "OpenAI reset-credit upstream returned HTTP 401: {}",
                    bounded_upstream_body(&body)
                ));
            }
            error
        }
        Error::Upstream {
            status,
            body,
            retry_after_seconds,
        } => {
            let retry_after = retry_after_seconds
                .map(|seconds| format!("; retry-after={seconds}s"))
                .unwrap_or_default();
            provider_admin_error(ProviderAdminErrorKind::BadGateway).with_message(format!(
                "OpenAI reset-credit upstream returned HTTP {status}{retry_after}: {}",
                bounded_upstream_body(&body)
            ))
        }
        Error::ConsumeResultUnknown => provider_admin_error(ProviderAdminErrorKind::Ambiguous)
            .with_message(
                "OpenAI reset-credit consume result is unknown; refresh the credit list before retrying",
            ),
    }
}

fn bounded_upstream_body(body: &str) -> String {
    const MAX_ADMIN_UPSTREAM_BODY_BYTES: usize = 8 * 1024;
    if body.len() <= MAX_ADMIN_UPSTREAM_BODY_BYTES {
        return body.to_owned();
    }
    let mut end = MAX_ADMIN_UPSTREAM_BODY_BYTES;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    body[..end].to_owned()
}

pub(super) fn map_catalog_error(error: CodexCredentialCatalogError) -> ProviderAdminError {
    use crate::credential::CredentialRepositoryError;
    use CodexCredentialCatalogError as Error;
    let problem = match error {
        Error::Credential(source) => {
            let problem = match &source {
                CredentialRepositoryError::InvalidCredentialData(_) => {
                    ProviderError::InvalidCatalogCredential
                }
                CredentialRepositoryError::RevisionConflict(_) => {
                    ProviderError::CatalogAccountChanged
                }
                CredentialRepositoryError::Store(_) => ProviderError::AccountStoreUnavailable,
            };
            return ProviderAdminError::from(problem).with_source(source);
        }
        Error::Store(source) => {
            return ProviderAdminError::from(ProviderError::CatalogStoreUnavailable)
                .with_source(source);
        }
        Error::InvalidEtag => ProviderError::InvalidCatalogVersion,
        Error::NoEligibleCredential => ProviderError::NoCatalogAccount,
        Error::ConcurrentUpdate => ProviderError::CatalogUpdating,
        Error::NoLocalCatalog => ProviderError::NoLocalCatalog,
        Error::Upstream { .. } => ProviderError::CatalogFailed,
        Error::Cache => ProviderError::CatalogCacheUnavailable,
        Error::Profile(source) => {
            return ProviderAdminError::from(ProviderError::CatalogProfileUnavailable)
                .with_source(source);
        }
    };
    problem.into()
}

pub(super) fn map_client_profile_error(
    error: crate::profile::selection::ClientProfileError,
) -> ProviderAdminError {
    use crate::profile::selection::ClientProfileError;
    let problem = match error {
        ClientProfileError::Invalid => ProviderError::InvalidProfile,
        ClientProfileError::InvalidInstallationSeed => ProviderError::InvalidInstallationSeed,
        ClientProfileError::InvalidUserAgent => ProviderError::InvalidUserAgent,
        ClientProfileError::CompanionHeadersRequired => ProviderError::ProfileHeadersRequired,
        ClientProfileError::CompanionHeadersConflict => ProviderError::ProfileHeadersMismatch,
        ClientProfileError::ReleaseUnavailable => ProviderError::ClientReleaseUnavailable,
    };
    problem.into()
}
