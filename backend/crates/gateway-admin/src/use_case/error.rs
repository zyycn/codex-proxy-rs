//! 管理端口错误到用例错误的统一分类与来源保留

use crate::model::{
    AdminError,
    problem::{CommonError, ProviderError},
};
use crate::ports::store::{AdminStoreError, AdminStoreErrorKind};

pub(super) fn map_store_error(error: AdminStoreError, resource: &'static str) -> AdminError {
    let problem = match error.kind() {
        AdminStoreErrorKind::Invalid => CommonError::InvalidRequest,
        AdminStoreErrorKind::NotFound => CommonError::NotFound,
        AdminStoreErrorKind::StaleRevision => CommonError::StaleRevision,
        AdminStoreErrorKind::DuplicateName => CommonError::DuplicateName,
        AdminStoreErrorKind::Conflict => CommonError::Conflict,
        AdminStoreErrorKind::Unavailable => CommonError::StorageUnavailable,
    };
    AdminError::from(problem).with_source(OperationFailure {
        operation: resource,
        source: error.into(),
    })
}

pub(super) fn map_provider_error(
    mut error: crate::ports::provider::ProviderAdminError,
    resource: &'static str,
) -> AdminError {
    use crate::ports::provider::ProviderAdminErrorKind as Kind;

    // 内部失败不能放行附带的公开提示，未确认的上游操作不能退化成可重试失败
    let problem = match (error.kind(), error.problem.take()) {
        (Kind::Internal, _) => CommonError::Internal.into(),
        (Kind::Ambiguous, Some(problem))
            if problem.kind() == crate::model::AdminErrorKind::UpstreamResultUnknown =>
        {
            *problem
        }
        (Kind::Ambiguous, _) => CommonError::UpstreamResultUnknown.into(),
        (_, Some(problem)) => *problem,
        (Kind::Invalid, None) => ProviderError::InvalidRequest.into(),
        (Kind::Unsupported, None) => ProviderError::Unsupported.into(),
        (Kind::NotFound, None) => ProviderError::NotFound.into(),
        (Kind::Conflict, None) => ProviderError::Conflict.into(),
        (Kind::BadGateway, None) => CommonError::UpstreamFailure.into(),
        (Kind::Unavailable, None) => ProviderError::Unavailable.into(),
        (Kind::CredentialRefreshRequired, None) => ProviderError::CredentialRefreshRequired.into(),
    };
    problem.with_source(OperationFailure {
        operation: resource,
        source: error.into(),
    })
}

// 用例的操作名补充端口资源上下文，底层分类与原始原因仍由来源持有
#[derive(Debug, thiserror::Error)]
#[error("admin operation failed: {operation}")]
struct OperationFailure {
    operation: &'static str,
    source: gateway_core::error::ErrorSource,
}
