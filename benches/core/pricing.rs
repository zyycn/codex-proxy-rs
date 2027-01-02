//! 以固定价目测量 Core 的美元金额转换、Token 费用明细与自定义倍率处理。

use gateway_core::metering::{
    CalculatedCost, CalculatedCostAmounts, CalculatedCostBreakdown, CalculatedCostRates,
    CostEstimate, Money, ProviderReportedCost, Usage,
};
use std::hint::black_box;

pub fn usage() -> Usage {
    Usage {
        input_tokens: Some(1_024),
        cached_input_tokens: Some(256),
        output_tokens: Some(128),
        total_tokens: Some(1_152),
        ..Default::default()
    }
}

pub fn reported() -> CostEstimate {
    ProviderReportedCost::from_usd_ticks(black_box(25_300_000))
        .unwrap()
        .into_estimate()
}

fn usd(ticks: u128) -> Money {
    ProviderReportedCost::from_usd_ticks(ticks).unwrap().total()
}

pub fn calculated(usage: &Usage) -> CalculatedCost {
    // 合成 Provider 给出单位为美元 tick / Token 的固定费率，Core 负责明细、倍率及舍入。
    let (input, output, cache) = black_box((20_000, 80_000, 2_000));
    let cached = usage.cached_input_tokens.unwrap();
    let input_amount = usd(input * u128::from(usage.input_tokens.unwrap() - cached));
    let output_amount = usd(output * u128::from(usage.output_tokens.unwrap()));
    let cache_amount = usd(cache * u128::from(cached));
    let total = input_amount
        .checked_add(output_amount)
        .unwrap()
        .checked_add(cache_amount)
        .unwrap();
    let amounts = CalculatedCostAmounts::new(
        input_amount,
        output_amount,
        cache_amount,
        usd(0),
        total,
        total,
    );
    let rates = CalculatedCostRates::new(
        usd(input * 1_000_000),
        usd(output * 1_000_000),
        usd(cache * 1_000_000),
        usd(0),
    );
    CalculatedCostBreakdown::new(amounts, rates, None, 100)
        .with_custom_multiplier(12_500)
        .unwrap()
        .calculated_cost()
}
