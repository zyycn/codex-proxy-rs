//! models.dev 的只读价目适配；固定地址、禁止跳转，不进入推理请求链路

use async_trait::async_trait;
use gateway_admin::{
    model::{AdminError, problem::PricingError},
    ports::pricing::{ExternalModelPrice, ExternalPrices, PricingSource, PricingSourceScope},
};
use gateway_core::metering::{TokenPrice, TokenPriceOverride};
use serde_json::Value;
use std::{collections::BTreeMap, time::Duration};

const SOURCE_URL: &str = "https://models.dev/api.json";
const MAX_BYTES: usize = 32 * 1024 * 1024;

pub struct ModelsDevPricing;

#[async_trait]
impl PricingSource for ModelsDevPricing {
    async fn fetch(&self, scope: &PricingSourceScope) -> Result<ExternalPrices, AdminError> {
        let client = gateway_egress::http_client(None)
            .map_err(|_| PricingError::SourceUnavailable)?
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| PricingError::SourceUnavailable)?;
        let mut response = client
            .get(SOURCE_URL)
            .send()
            .await
            .map_err(|_| PricingError::SourceUnavailable)?
            .error_for_status()
            .map_err(|_| PricingError::SourceUnavailable)?;
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| PricingError::SourceUnavailable)?
        {
            if chunk.len() > MAX_BYTES.saturating_sub(body.len()) {
                return Err(PricingError::SourceUnavailable.into());
            }
            body.extend_from_slice(&chunk);
        }
        decode_catalog(&body, scope)
    }
}

/// 读取文本参考价；外部模型如何对应网关模型由 Provider 登记
pub fn decode_catalog(
    body: &[u8],
    scope: &PricingSourceScope,
) -> Result<ExternalPrices, AdminError> {
    let catalog: Value =
        serde_json::from_slice(body).map_err(|_| PricingError::SourceUnavailable)?;
    let mut result = ExternalPrices::new();
    for provider in scope.vendors() {
        let Some(models) = catalog
            .get(provider)
            .and_then(|p| p.get("models"))
            .and_then(Value::as_object)
        else {
            if scope.requires_catalog(provider) {
                return Err(PricingError::SourceUnavailable.into());
            }
            continue;
        };
        let mut prices = BTreeMap::new();
        for (model, value) in models {
            if model.is_empty()
                || model.len() > 128
                || model.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                continue;
            }
            prices.insert(model.clone(), model_price(value));
        }
        if !prices.is_empty() {
            result.insert(provider.to_owned(), prices);
        }
    }
    if !result
        .values()
        .any(|models| models.values().any(Option::is_some))
    {
        return Err(PricingError::SourceUnavailable.into());
    }
    Ok(result)
}

fn model_price(model: &Value) -> Option<ExternalModelPrice> {
    let output = model.pointer("/modalities/output")?.as_array()?;
    if output.len() != 1 || output[0].as_str()? != "text" {
        return None;
    }
    let cost = model.get("cost")?;
    let long = if let Some(tiers) = cost.get("tiers") {
        match tiers.as_array()?.as_slice() {
            [] => None,
            [tier] => {
                let band = tier.get("tier")?;
                // models.dev 把省略的类型定义为 context
                if band.get("type").is_some_and(|kind| kind != "context") {
                    return None;
                }
                Some((band.get("size")?.as_u64()?, tier))
            }
            _ => return None,
        }
    } else {
        cost.get("context_over_200k").map(|tier| (200_000, tier))
    };
    let (standard, mut has_distinct_audio_input_price) = rates(cost)?;
    let long_context = if let Some((threshold, tier)) = long {
        let (rates, distinct_audio) = rates(tier)?;
        has_distinct_audio_input_price |= distinct_audio;
        Some((threshold, rates))
    } else {
        None
    };
    Some(ExternalModelPrice {
        standard,
        long_context,
        has_distinct_audio_input_price,
    })
}

fn rates(cost: &Value) -> Option<(TokenPriceOverride, bool)> {
    if cost.get("reasoning").is_some() || cost.get("output_audio").is_some() {
        return None;
    }
    let price = |key: &str| -> Option<TokenPrice> {
        cost.get(key)?.as_number()?.to_string().try_into().ok()
    };
    let input = price("input")?;
    // 音频与文本同价时可共用输入价，解析失败不能视为同价
    let distinct_audio = cost.get("input_audio").is_some() && price("input_audio") != Some(input);
    let rates = TokenPriceOverride {
        input,
        output: price("output")?,
        // 没有缓存折扣的模型按普通输入价；不能把缺项解释成免费
        cache_read: if cost.get("cache_read").is_some() {
            price("cache_read")?
        } else {
            input
        },
        cache_write: if cost.get("cache_write").is_some() {
            price("cache_write")?
        } else {
            input
        },
    };
    Some((rates, distinct_audio))
}
