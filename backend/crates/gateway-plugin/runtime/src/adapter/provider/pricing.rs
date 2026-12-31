//! 按实际型号冻结插件计费规则和宿主标准档覆盖，用量计费保留定点精度

use gateway_core::{
    engine::AttemptContext,
    error::{ProviderDiagnostic, ProviderError, ProviderErrorKind},
    metering::{
        CalculatedCost, CalculatedCostAmounts, CalculatedCostBreakdown, CalculatedCostRates,
        CurrencyCode, Decimal, ModelPriceOverride, Money, TokenPrice, TokenPriceOverride, Usage,
    },
    routing::UpstreamModelId,
    upstream::UpstreamSendState,
};
use gateway_plugin_sdk::call::provider::ProviderPrice;

use super::reject;
use crate::adapter::upstream_adapter::reported_cost;

pub(super) struct Pricing {
    pub(super) price: Option<ProviderPrice>,
    pub(super) multiplier_bps: u32,
    pub(super) tokens: Option<TokenPricing>,
}

pub(super) struct TokenPricing {
    rates: TokenPriceOverride,
    multiplier_bps: u32,
}

impl Pricing {
    pub(super) fn for_request(
        context: &AttemptContext,
        provider: &str,
        model: Option<&UpstreamModelId>,
        declared: Option<&ProviderPrice>,
    ) -> Result<Self, ProviderError> {
        let settings = model.and_then(|model| {
            context
                .pricing()
                .get(provider)
                .and_then(|prices| prices.get(model.as_str()))
        });
        let pricing = Self::resolve(declared, settings)?;
        if context.requires_pricing() && pricing.price.is_none() {
            return Err(
                reject(ProviderErrorKind::RequestPolicyDenied).with_diagnostic(
                    ProviderDiagnostic::new("使用有预算限制的密钥前，请先配置相应价目")
                        .with_classification("pricing", "provider_price_missing"),
                ),
            );
        }
        Ok(pricing)
    }

    pub(super) fn calculate(
        &self,
        cost_usd: Option<&str>,
        usage: &Usage,
    ) -> Result<Option<CalculatedCost>, ProviderError> {
        if let Some(tokens) = &self.tokens {
            return Ok(tokens.calculate(usage));
        }
        reported_cost(
            self.price.as_ref(),
            self.multiplier_bps,
            cost_usd,
            UpstreamSendState::Ambiguous,
        )
    }

    fn resolve(
        declared: Option<&ProviderPrice>,
        settings: Option<&ModelPriceOverride>,
    ) -> Result<Self, ProviderError> {
        let multiplier_bps = settings.map_or(10_000, |entry| entry.multiplier_bps);
        let (price, rates) = if let Some(standard) =
            settings.and_then(|item| item.bands.get("standard"))
        {
            (
                Some(ProviderPrice::Tokens {
                    input_per_million: standard.input.into(),
                    output_per_million: standard.output.into(),
                    cached_input_per_million: Some(standard.cache_read.into()),
                }),
                Some(standard.clone()),
            )
        } else if let Some(ProviderPrice::Tokens {
            input_per_million,
            output_per_million,
            cached_input_per_million,
        }) = declared
        {
            let parse = |value: &String| {
                TokenPrice::try_from(value.clone()).map_err(|_| reject(ProviderErrorKind::Protocol))
            };
            let input = parse(input_per_million)?;
            (
                declared.cloned(),
                Some(TokenPriceOverride {
                    input,
                    output: parse(output_per_million)?,
                    cache_read: cached_input_per_million
                        .as_ref()
                        .map(parse)
                        .transpose()?
                        .unwrap_or(input),
                    cache_write: input,
                }),
            )
        } else {
            (declared.cloned(), None)
        };
        Ok(Self {
            price,
            multiplier_bps,
            tokens: rates.map(|rates| TokenPricing {
                rates,
                multiplier_bps,
            }),
        })
    }
}

impl TokenPricing {
    pub(super) fn calculate(&self, usage: &Usage) -> Option<CalculatedCost> {
        let read = usage.cached_input_tokens.unwrap_or_default();
        let write = usage.cache_write_input_tokens.unwrap_or_default();
        let regular = usage.input_tokens?.checked_sub(read)?.checked_sub(write)?;
        let usd = CurrencyCode::new("USD").ok()?;
        let amount = |price: TokenPrice, count: u64| {
            let ticks = price.ticks_per_token().checked_mul(u128::from(count))?;
            Some(Money::new(Decimal::from_scaled(ticks).ok()?, usd))
        };
        let input = amount(self.rates.input, regular)?;
        let output = amount(self.rates.output, usage.output_tokens?)?;
        let cached = amount(self.rates.cache_read, read)?;
        let written = amount(self.rates.cache_write, write)?;
        let total = input
            .checked_add(output)?
            .checked_add(cached)?
            .checked_add(written)?;
        let rates = CalculatedCostRates::new(
            amount(self.rates.input, 1_000_000)?,
            amount(self.rates.output, 1_000_000)?,
            amount(self.rates.cache_read, 1_000_000)?,
            amount(self.rates.cache_write, 1_000_000)?,
        );
        let amounts = CalculatedCostAmounts::new(input, output, cached, written, total, total);
        Some(
            CalculatedCostBreakdown::new(amounts, rates, None, 100)
                .with_custom_multiplier(self.multiplier_bps)?
                .calculated_cost(),
        )
    }
}
