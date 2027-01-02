//! HTTP 输入校验仅记录公开字段与校验规则，不保存表单值

use gateway_admin::model::{
    AdminError as ServiceError, PageSize,
    observability::ObservabilityPageSize,
    problem::{ArrayItem, FieldViolation},
};

/// 同一表单可返回多个字段错误。业务失败则单独返回原 Problem
#[derive(Debug, Clone)]
pub struct WireValidationError {
    field: &'static str,
    failure: Failure,
}

#[derive(Debug, Clone)]
enum Failure {
    Fields(Vec<FieldViolation>),
    Problem(ServiceError),
}

impl WireValidationError {
    /// 字段值无效
    #[must_use]
    pub fn new(field: &'static str) -> Self {
        Self::violation(field, FieldViolation::invalid(field))
    }

    pub(crate) fn required(field: &'static str) -> Self {
        Self::violation(field, FieldViolation::required(field))
    }

    pub(crate) fn range(field: &'static str, min: usize, max: usize) -> Self {
        Self::violation(field, FieldViolation::range(field, min, max))
    }

    fn violation(field: &'static str, violation: FieldViolation) -> Self {
        Self {
            field,
            failure: Failure::Fields(vec![violation]),
        }
    }

    pub(crate) fn problem(field: &'static str, error: impl Into<ServiceError>) -> Self {
        Self {
            field,
            failure: Failure::Problem(error.into()),
        }
    }

    pub(crate) fn at_item(mut self, item: ArrayItem) -> Self {
        if let Failure::Fields(fields) = &mut self.failure {
            for field in fields {
                field.at_item(item);
            }
        }
        self
    }

    /// 第一个未通过校验的字段名
    #[must_use]
    pub const fn field(&self) -> &'static str {
        self.field
    }

    pub(crate) fn check<'a>(
        errors: impl IntoIterator<Item = Option<&'a Self>>,
    ) -> Result<(), Self> {
        let mut errors = errors.into_iter().flatten();
        let Some(first) = errors.next() else {
            return Ok(());
        };
        let mut combined = first.clone();
        if let Failure::Fields(fields) = &mut combined.failure {
            for error in errors {
                match &error.failure {
                    Failure::Fields(more) => fields.extend_from_slice(more),
                    Failure::Problem(_) => return Err(error.clone()),
                }
            }
        }
        Err(combined)
    }
}

impl From<WireValidationError> for ServiceError {
    fn from(error: WireValidationError) -> Self {
        match error.failure {
            Failure::Fields(fields) => Self::validation(fields),
            Failure::Problem(problem) => problem,
        }
    }
}

fn page_number(page: Option<u32>, field: &'static str) -> Result<u32, WireValidationError> {
    let page = page.unwrap_or(1);
    if page == 0 {
        return Err(WireValidationError::range(field, 1, u32::MAX as usize));
    }
    Ok(page)
}

pub(crate) fn page_size(size: impl Into<u32>) -> Result<PageSize, WireValidationError> {
    u16::try_from(size.into())
        .ok()
        .and_then(|value| PageSize::new(value).ok())
        .ok_or_else(|| WireValidationError::range("pageSize", 1, usize::from(PageSize::MAX)))
}

/// 账号和分组共用页码与默认大小
pub(crate) fn pagination(
    page: Option<u32>,
    size: Option<u32>,
) -> Result<(u32, PageSize), WireValidationError> {
    Ok((page_number(page, "page")?, page_size(size.unwrap_or(50))?))
}

/// 用量和诊断查询的页大小限制更低
pub(crate) fn observability_pagination(
    current_page: Option<u32>,
    size: u16,
) -> Result<(u32, ObservabilityPageSize), WireValidationError> {
    let current_page = page_number(current_page, "currentPage")?;
    let size = ObservabilityPageSize::new(size).map_err(|_| {
        WireValidationError::range("pageSize", 1, usize::from(ObservabilityPageSize::MAX))
    })?;
    Ok((current_page, size))
}
