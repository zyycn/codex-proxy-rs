//! 管理端公共 wire、批量结果与 Problem 响应

use std::fmt;

use axum::{
    Json,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use gateway_admin::model::{
    AdminError as ServiceError, BatchResult,
    problem::{FieldViolation, Problem},
};
use serde::{Deserialize, Serialize};

pub use crate::WireValidationError;

/// 页码分页元数据
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageMeta {
    page: u32,
    page_size: u32,
    total: u64,
    total_pages: u32,
}

impl PageMeta {
    /// 由分页 owner 已经校验并计算的事实构造 wire metadata
    #[must_use]
    pub const fn new(page: u32, page_size: u32, total: u64, total_pages: u32) -> Self {
        Self {
            page,
            page_size,
            total,
            total_pages,
        }
    }

    /// 当前页，从 1 开始
    #[must_use]
    pub const fn page(self) -> u32 {
        self.page
    }

    /// 每页数量
    #[must_use]
    pub const fn page_size(self) -> u32 {
        self.page_size
    }

    /// 全部记录数量
    #[must_use]
    pub const fn total(self) -> u64 {
        self.total
    }

    /// 总页数
    #[must_use]
    pub const fn total_pages(self) -> u32 {
        self.total_pages
    }
}

/// 管理端只序列化公开的 Problem，保留原错误供诊断中间件使用
#[derive(Debug)]
pub struct AdminError {
    error: ServiceError,
}

impl<T: Into<ServiceError>> From<T> for AdminError {
    fn from(value: T) -> Self {
        Self {
            error: value.into(),
        }
    }
}

impl AdminError {
    pub fn validation(errors: Vec<FieldViolation>) -> Self {
        ServiceError::validation(errors).into()
    }

    pub fn invalid_field(field: &'static str) -> Self {
        Self::validation(vec![FieldViolation::invalid(field)])
    }

    pub fn required_field(field: &'static str) -> Self {
        Self::validation(vec![FieldViolation::required(field)])
    }

    pub fn field_range(field: &'static str, min: usize, max: usize) -> Self {
        Self::validation(vec![FieldViolation::range(field, min, max)])
    }
}

impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.error.problem().status)
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut response = (
            status,
            [(header::CONTENT_TYPE, "application/problem+json")],
            Json(self.error.problem()),
        )
            .into_response();
        if let Some(seconds) = self.error.problem().retry_seconds() {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, seconds.into());
        }
        response.extensions_mut().insert(self.error);
        response
    }
}

impl fmt::Display for AdminError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.error.problem().title)
    }
}

/// 带独立 HTTP 状态的管理端响应
pub struct AdminResponse<T: Serialize> {
    status: StatusCode,
    body: T,
}

impl<T: Serialize> AdminResponse<T> {
    #[must_use]
    pub fn new(status: StatusCode, body: T) -> Self {
        Self { status, body }
    }
}

impl<T: Serialize> IntoResponse for AdminResponse<T> {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

/// 页码分页响应数据
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminPageData<T> {
    items: Vec<T>,
    page: PageMeta,
}

impl<T> AdminPageData<T> {
    /// 组合查询 owner 返回的当前页数据与分页事实
    #[must_use]
    pub const fn new(items: Vec<T>, page: PageMeta) -> Self {
        Self { items, page }
    }

    /// 当前页记录
    #[must_use]
    pub fn items(&self) -> &[T] {
        &self.items
    }

    /// 分页元数据
    #[must_use]
    pub const fn page(&self) -> PageMeta {
        self.page
    }

    /// 拆分分页数据
    #[must_use]
    pub fn into_parts(self) -> (Vec<T>, PageMeta) {
        (self.items, self.page)
    }
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(super) enum BatchView<T> {
    Succeeded { data: T },
    Failed { problem: Problem },
    Skipped,
}

impl<V> BatchView<V> {
    pub(super) fn project<T>(result: BatchResult<T>, project: impl FnOnce(T) -> V) -> Self {
        match result {
            BatchResult::Completed(Ok(value)) => BatchView::Succeeded {
                data: project(value),
            },
            BatchResult::Completed(Err(error)) => BatchView::Failed {
                problem: error.into_problem(),
            },
            BatchResult::Skipped => BatchView::Skipped,
        }
    }
}

pub(super) fn batch_response<T, V: Serialize>(
    results: Vec<BatchResult<T>>,
    project: impl Fn(T) -> V,
) -> axum::response::Response {
    let diagnostic = results.iter().find_map(|result| match result {
        BatchResult::Completed(Err(error)) if error.error_details().is_some() => {
            Some(error.clone())
        }
        _ => None,
    });
    #[derive(Serialize)]
    struct Results<T> {
        items: Vec<BatchView<T>>,
    }
    let items: Vec<BatchView<V>> = results
        .into_iter()
        .map(|result| BatchView::project(result, &project))
        .collect();
    let mut response = AdminResponse::new(StatusCode::OK, Results { items }).into_response();
    if let Some(diagnostic) = diagnostic {
        response.extensions_mut().insert(diagnostic);
    }
    response
}
