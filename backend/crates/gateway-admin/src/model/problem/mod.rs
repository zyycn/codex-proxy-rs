//! 管理端公开错误。按领域声明一次类型、分类和可公开参数，供响应、任务及契约生成复用。

use super::{AdminError, AdminErrorKind};
use serde::{Deserialize, Serialize};

/// 不从 Display、内部来源或上游载荷构造公开内容。
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    #[serde(rename = "type")]
    pub type_uri: String,
    pub title: String,
    pub status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<Outcome>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "openapi", schema(required = false))]
    errors: Vec<FieldViolation>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Outcome {
    Unknown,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldViolation {
    #[cfg_attr(feature = "openapi", schema(format = "json-pointer"))]
    pointer: String,
    #[serde(rename = "type")]
    type_uri: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<serde_json::Value>,
}

/// 标量项直接对应下标，对象项还需保留相对字段路径
#[derive(Clone, Copy)]
pub enum ArrayItem {
    Scalar(usize),
    Object(usize),
}

impl FieldViolation {
    fn new(field: &'static str, rule: ValidationError) -> Self {
        let problem = AdminError::from(rule).into_problem();
        Self {
            pointer: format!(
                "/{}",
                field
                    .replace('~', "~0")
                    .replace('/', "~1")
                    .replace('.', "/")
            ),
            type_uri: problem.type_uri,
            params: problem.params,
        }
    }

    #[must_use]
    pub fn invalid(field: &'static str) -> Self {
        Self::new(field, ValidationError::Invalid)
    }
    #[must_use]
    pub fn required(field: &'static str) -> Self {
        Self::new(field, ValidationError::Required)
    }
    #[must_use]
    pub fn range(field: &'static str, min: usize, max: usize) -> Self {
        Self::new(field, ValidationError::OutOfRange { min, max })
    }

    pub fn at_item(&mut self, item: ArrayItem) {
        self.pointer = match item {
            ArrayItem::Scalar(index) => format!("/{index}"),
            ArrayItem::Object(index) => format!("/{index}{}", self.pointer),
        };
    }
}

#[derive(Clone, Copy)]
pub struct ProblemSpec {
    pub type_uri: &'static str,
    pub title: &'static str,
    pub kind: AdminErrorKind,
    pub status: u16,
    pub parameters: &'static [(&'static str, &'static str)],
}

impl ProblemSpec {
    pub(super) fn build(self, params: Option<serde_json::Value>) -> Problem {
        Problem {
            type_uri: self.type_uri.into(),
            title: self.title.into(),
            status: self.status,
            params,
            outcome: (self.kind == AdminErrorKind::UpstreamResultUnknown)
                .then_some(Outcome::Unknown),
            errors: Vec::new(),
        }
    }
}

impl Problem {
    #[must_use]
    pub fn retry_seconds(&self) -> Option<u64> {
        self.params.as_ref()?.get("seconds")?.as_u64()
    }

    #[must_use]
    pub fn validation(errors: Vec<FieldViolation>) -> Self {
        let mut problem = VALIDATION.build(None);
        problem.errors = errors;
        problem
    }
}

static VALIDATION: ProblemSpec = ProblemSpec {
    type_uri: "/problems/validation",
    title: "Validation failed",
    kind: AdminErrorKind::Invalid,
    status: 422,
    parameters: &[],
};

// HTTP 的细分状态不会改变主动服务或插件使用的内部分类。
const fn classification(kind: AdminErrorKind) -> (AdminErrorKind, u16) {
    use AdminErrorKind::*;
    (
        kind,
        match kind {
            Invalid => 400,
            Unauthorized => 401,
            Forbidden => 403,
            NotFound => 404,
            Conflict => 409,
            RateLimited => 429,
            Internal => 500,
            BadGateway | UpstreamResultUnknown => 502,
            Unavailable => 503,
        },
    )
}

macro_rules! classify {
    (Unprocessable) => {
        (super::AdminErrorKind::Invalid, 422)
    };
    (MethodNotAllowed) => {
        (super::AdminErrorKind::Invalid, 405)
    };
    (PayloadTooLarge) => {
        (super::AdminErrorKind::Invalid, 413)
    };
    (UnsupportedMediaType) => {
        (super::AdminErrorKind::Invalid, 415)
    };
    ($kind:ident) => {
        super::classification(super::AdminErrorKind::$kind)
    };
}

// 类型路径显式固定，Rust 变体重命名不会改变对外协议。
macro_rules! admin_problems {
    ($name:ident ($domain:literal) { $(
        $variant:ident $( { $( $key:ident : $ty:ty ),+ $(,)? } )? => $kind:ident, $slug:literal, $title:literal;
    )+ }) => {
        #[derive(Debug, Clone, thiserror::Error)]
        pub enum $name {
            $( #[error($title)] $variant $( { $( $key: $ty ),+ } )?, )+
        }

        impl $name {
            pub(super) const CATALOG: &'static [super::ProblemSpec] = &[$(
                super::ProblemSpec {
                    type_uri: concat!("/problems/", $domain, "/", $slug),
                    title: $title,
                    kind: classify!($kind).0,
                    status: classify!($kind).1,
                    parameters: &[$($( (stringify!($key), stringify!($ty)), )+)?],
                },
            )+];
        }

        impl From<$name> for super::AdminError {
            fn from(value: $name) -> Self {
                // 同一展开顺序让变体索引与目录项一一对应，无需按字符串查找
                enum Index { $( $variant, )+ }
                match value {
                    $( $name::$variant $( { $( $key ),+ } )? => {
                        let spec = $name::CATALOG[Index::$variant as usize];
                        Self::from_spec(spec, admin_problems!(@params $( $( $key ),+ )?))
                    } )+
                }
            }
        }
    };
    (@params) => { None };
    (@params $( $key:ident ),+) => { Some(serde_json::json!({ $(stringify!($key): $key),+ })) };
}

mod account;
mod common;
mod input;
mod plugin;
mod provider;
mod resource;
mod runtime;

pub use account::*;
pub use common::*;
pub use input::*;
pub use plugin::*;
pub use provider::*;
pub use resource::*;
pub use runtime::*;

/// 公开错误目录同时供契约生成与跨语言校验使用。
pub fn catalog() -> impl Iterator<Item = &'static ProblemSpec> {
    [
        std::slice::from_ref(&VALIDATION),
        AccountError::CATALOG,
        CommonError::CATALOG,
        AuthError::CATALOG,
        ImportError::CATALOG,
        ValidationError::CATALOG,
        InputError::CATALOG,
        PluginError::CATALOG,
        ProviderError::CATALOG,
        GroupError::CATALOG,
        KeyError::CATALOG,
        ProxyError::CATALOG,
        SettingsError::CATALOG,
        PricingError::CATALOG,
        UsageError::CATALOG,
        SystemError::CATALOG,
        BackupError::CATALOG,
        RuntimeError::CATALOG,
    ]
    .into_iter()
    .flatten()
}
