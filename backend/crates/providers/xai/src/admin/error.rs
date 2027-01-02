//! Provider 错误到管理合同的唯一映射

use crate::credential::{
    FailureClass, GrokCredentialCatalogError, GrokCredentialRefreshError,
    GrokCredentialRepositoryError, GrokQuotaError, OAuthError,
};
use gateway_admin::model::problem::ProviderError;
use gateway_admin::ports::provider::{ProviderAdminError, ProviderAdminErrorKind};
use gateway_core::error::StoreErrorKind;
use gateway_core::provider_ports::{ProviderStoreError, ProviderStoreErrorKind};

pub(super) fn provider_error(kind: ProviderAdminErrorKind) -> ProviderAdminError {
    ProviderAdminError::new(kind)
}
pub(super) fn map_failure_class(class: FailureClass) -> ProviderAdminError {
    let problem = match class {
        FailureClass::OutboundDenied => ProviderError::OutboundDenied,
        FailureClass::Transient => ProviderError::AuthUnavailable,
        FailureClass::Ambiguous => ProviderError::AuthUnknown,
        FailureClass::CredentialPermanent => ProviderError::CredentialRejected,
        FailureClass::ConfigurationPermanent => ProviderError::InvalidAuthConfig,
        FailureClass::UserActionRequired => ProviderError::AuthConfirmationRequired,
        FailureClass::Security => ProviderError::AuthVerificationFailed,
        FailureClass::Unsupported => {
            return provider_error(ProviderAdminErrorKind::Unsupported)
                .with_problem(ProviderError::AuthUnsupported);
        }
    };
    problem.into()
}

pub(super) fn map_oauth_error(error: OAuthError) -> ProviderAdminError {
    map_failure_class(error.class())
}

pub(super) fn map_provider_store_error(error: ProviderStoreError) -> ProviderAdminError {
    provider_error(match error.kind() {
        ProviderStoreErrorKind::InvalidData => ProviderAdminErrorKind::Invalid,
        ProviderStoreErrorKind::Conflict => ProviderAdminErrorKind::Conflict,
        ProviderStoreErrorKind::Unavailable => ProviderAdminErrorKind::Unavailable,
    })
}
pub(super) fn map_store_error(error: gateway_core::error::StoreError) -> ProviderAdminError {
    provider_error(match error.kind() {
        StoreErrorKind::Conflict => ProviderAdminErrorKind::Conflict,
        StoreErrorKind::InvalidData | StoreErrorKind::InvalidState => {
            ProviderAdminErrorKind::NotFound
        }
        StoreErrorKind::Unavailable => ProviderAdminErrorKind::Unavailable,
        _ => ProviderAdminErrorKind::Internal,
    })
    .with_source(error)
}

pub(super) fn map_repository_error(error: GrokCredentialRepositoryError) -> ProviderAdminError {
    use GrokCredentialRepositoryError as Error;
    provider_error(match &error {
        Error::InvalidInput(_)
        | Error::WrongProviderKind
        | Error::IdentityRebind
        | Error::InvalidCredentialData(_) => ProviderAdminErrorKind::Invalid,
        Error::CredentialNotFound => ProviderAdminErrorKind::NotFound,
        Error::StaleCredentialRevision(_) | Error::Conflict(_) | Error::RevisionOverflow => {
            ProviderAdminErrorKind::Conflict
        }
        Error::Store(_) => ProviderAdminErrorKind::Unavailable,
    })
    .with_source(error)
}

pub(super) fn map_refresh_error(error: GrokCredentialRefreshError) -> ProviderAdminError {
    use crate::GrokRefreshFailure as Failure;
    use GrokCredentialRefreshError as Error;
    let problem = match error {
        Error::Repository(error) => return map_repository_error(error),
        Error::Lease(error) => return map_provider_store_error(error),
        Error::LeaseBusy => ProviderError::RefreshBusy,
        Error::InvalidRefreshResponse => ProviderError::RefreshResponseInvalid,
        Error::Preparation => ProviderError::RefreshNotReady,
        Error::ManualFailure(failure) => match failure {
            Failure::OutboundDenied => ProviderError::OutboundDenied,
            Failure::Transient => ProviderError::RefreshConnectFailed,
            Failure::Ambiguous => ProviderError::RefreshUnknown,
            Failure::InvalidGrant => ProviderError::RefreshTokenInvalid,
            Failure::Banned => ProviderError::AccountDisabled,
            Failure::Rejected => ProviderError::RefreshFailed,
        },
    };
    problem.into()
}

pub(super) fn map_quota_error(error: GrokQuotaError) -> ProviderAdminError {
    use GrokQuotaError as Error;
    let problem = match error {
        Error::AccountUnavailable => ProviderError::QuotaAccountUnavailable,
        Error::StaleCredentialSnapshot => ProviderError::CredentialsChanged,
        Error::InvalidData => ProviderError::InvalidQuotaData,
        Error::Upstream => ProviderError::QuotaFailed,
        Error::Store => ProviderError::QuotaUnavailable,
        Error::Profile(source) => {
            return ProviderAdminError::from(ProviderError::ProfileUnavailable).with_source(source);
        }
    };
    problem.into()
}

pub(super) fn map_catalog_error(error: GrokCredentialCatalogError) -> ProviderAdminError {
    use GrokCredentialCatalogError as Error;
    let problem = match error {
        Error::InvalidCredentialData => ProviderError::InvalidCatalogCredential,
        Error::ConflictingModelFacts => ProviderError::CatalogInconsistent,
        Error::NoEligibleCredential => ProviderError::NoCatalogAccount,
        Error::Upstream => ProviderError::CatalogFailed,
        Error::Cache | Error::Store => ProviderError::CatalogUnavailable,
        Error::Profile(source) => {
            return ProviderAdminError::from(ProviderError::ProfileUnavailable).with_source(source);
        }
    };
    problem.into()
}
