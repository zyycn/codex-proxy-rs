//! Antigravity 参考价目与本地费用估算入口

mod calculate;
mod catalog;

pub(crate) const LONG_CONTEXT_THRESHOLD: u64 = 200_000;

pub(crate) use calculate::{
    calculate, effective_pricing, supports_pricing, supports_pricing_fields,
};
pub(crate) use catalog::SUPPORTED_PRICING_BANDS;
pub(crate) use catalog::{defaults, source_models};
