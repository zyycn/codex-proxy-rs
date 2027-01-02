//! 独立平台注册和管理发布共用的模型目录校验

use gateway_admin::model::{AdminError, problem::RuntimeError};
use gateway_core::{account::ProviderAccountId, metering::TokenPrice, routing::UpstreamModelId};
use gateway_plugin_sdk::call::provider::{ProviderModel, ProviderPrice};
use std::collections::BTreeSet;

pub(crate) fn validate_models(models: &[ProviderModel]) -> Result<(), AdminError> {
    let mut ids = BTreeSet::new();
    let mut upstream = BTreeSet::new();
    for model in models {
        let id = &model.id;
        // 短名保留足够空间容纳最长平台标识及分隔符
        if id.trim().is_empty()
            || id.len() > 191
            || id.chars().any(char::is_control)
            || !ids.insert(id)
        {
            return Err(RuntimeError::InvalidModelName.into());
        }
        UpstreamModelId::new(model.upstream_model.clone())
            .map_err(|_| RuntimeError::InvalidUpstreamModel)?;
        if !upstream.insert(&model.upstream_model) {
            return Err(RuntimeError::ModelMappingRequired.into());
        }
        let mut accounts = BTreeSet::new();
        for account in &model.account_ids {
            if !accounts.insert(account) || ProviderAccountId::new(account.clone()).is_err() {
                return Err(RuntimeError::InvalidModelAccount.into());
            }
        }
        if model.operations.is_empty()
            || model.operations.iter().collect::<BTreeSet<_>>().len() != model.operations.len()
            || model.features.iter().collect::<BTreeSet<_>>().len() != model.features.len()
            || model.max_output_tokens == Some(0)
        {
            return Err(RuntimeError::InvalidModel.into());
        }
        validate_price(model.price.as_ref())?;
    }
    Ok(())
}

pub(crate) fn validate_price(price: Option<&ProviderPrice>) -> Result<(), AdminError> {
    if let Some(ProviderPrice::Tokens {
        input_per_million,
        output_per_million,
        cached_input_per_million,
    }) = price
    {
        for value in [input_per_million, output_per_million]
            .into_iter()
            .chain(cached_input_per_million)
        {
            TokenPrice::try_from(value.clone()).map_err(|_| RuntimeError::InvalidPrice)?;
        }
    }
    Ok(())
}
