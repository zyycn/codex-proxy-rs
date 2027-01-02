//! 管理端 JSON、Query 与 Path extractor 的稳定 rejection 映射

use axum::{
    Json,
    extract::{
        FromRequest, FromRequestParts, OptionalFromRequest, Path, Query, Request,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{StatusCode, request::Parts},
};
use serde::de::DeserializeOwned;

use super::AdminError;
use gateway_admin::model::problem::{CommonError, InputError};

/// 将 Axum JSON rejection 收口为管理端 Problem
pub struct AdminJson<T>(pub T);

impl<T, S> FromRequest<S> for AdminJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = AdminError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        <Json<T> as FromRequest<S>>::from_request(request, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(map_json_rejection)
    }
}

impl<T, S> OptionalFromRequest<S> for AdminJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = AdminError;

    async fn from_request(request: Request, state: &S) -> Result<Option<Self>, Self::Rejection> {
        <Json<T> as OptionalFromRequest<S>>::from_request(request, state)
            .await
            .map(|value| value.map(|Json(value)| Self(value)))
            .map_err(map_json_rejection)
    }
}

/// 将 Axum Query rejection 收口为管理端 Problem
pub struct AdminQuery<T>(pub T);

impl<T, S> FromRequestParts<S> for AdminQuery<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Query::<T>::from_request_parts(parts, state)
            .await
            .map(|Query(value)| Self(value))
            .map_err(map_query_rejection)
    }
}

/// 路径错误只返回固定类型，不回显路径值
pub(crate) struct AdminPath<T>(pub T);

impl<T, S> FromRequestParts<S> for AdminPath<T>
where
    T: DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Path::<T>::from_request_parts(parts, state)
            .await
            .map(|Path(value)| Self(value))
            .map_err(|_| InputError::InvalidPath.into())
    }
}

fn map_json_rejection(rejection: JsonRejection) -> AdminError {
    let status = rejection.status();
    match rejection {
        JsonRejection::JsonSyntaxError(_) => CommonError::MalformedJson.into(),
        JsonRejection::MissingJsonContentType(_) => CommonError::JsonRequired.into(),
        JsonRejection::BytesRejection(_) if status == StatusCode::PAYLOAD_TOO_LARGE => {
            CommonError::PayloadTooLarge.into()
        }
        JsonRejection::BytesRejection(_) => CommonError::Internal.into(),
        _ => CommonError::InvalidBody.into(),
    }
}

fn map_query_rejection(_: QueryRejection) -> AdminError {
    CommonError::InvalidQuery.into()
}
