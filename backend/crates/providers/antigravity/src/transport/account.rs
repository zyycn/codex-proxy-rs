//! Antigravity 账号套餐与额度的原生合同

use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct License {
    pub(crate) user_tier: String,
    #[serde(default)]
    pub(crate) tier_display_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuotaStatus {
    pub(crate) quota_summary: QuotaSummary,
    #[serde(default)]
    pub(crate) buckets: Vec<ModelBucket>,
    #[serde(default)]
    pub(crate) available_credits: Vec<Credit>,
}

#[derive(Deserialize)]
pub(crate) struct ModelBucket {
    pub(crate) model: QuotaModel,
    #[serde(flatten)]
    pub(crate) quota: ModelQuota,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuotaModel {
    pub(crate) model_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Tier {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(
        default,
        rename = "availableCredits",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub(crate) available_credits: Vec<Credit>,
}

pub(crate) const GOOGLE_ONE_AI: &str = "GOOGLE_ONE_AI";

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Credit {
    #[serde(default)]
    credit_type: serde_json::Value,
    #[serde(default = "zero_credit_amount")]
    credit_amount: serde_json::Value,
    #[serde(default, alias = "minimumCreditAmountForUsage")]
    minimum_usable_credit_amount: serde_json::Value,
}

fn zero_credit_amount() -> serde_json::Value {
    // proto3 JSON 可以省略值为零的 int64 字段
    serde_json::Value::String("0".into())
}

pub(crate) fn remaining_credit(event: &gateway_core::event::ProviderEvent) -> Option<Credit> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Usage {
        remaining_credits: Vec<Credit>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Response {
        credit_usage_metadata: Usage,
    }
    let wire = event.wire_event()?;
    let usage: Usage = if wire.has_json_data() {
        serde_json::from_value(wire.data().get("creditUsageMetadata")?.clone()).ok()?
    } else {
        serde_json::from_slice::<Response>(wire.raw_json_body()?)
            .ok()?
            .credit_usage_metadata
    };
    usage
        .remaining_credits
        .into_iter()
        .find(|credit| credit.is_google_one() && credit.balance().is_some())
}

impl Credit {
    pub(crate) fn is_google_one(&self) -> bool {
        self.credit_type == GOOGLE_ONE_AI || self.credit_type.as_u64() == Some(1)
    }
    // protobuf 的 int64 通常编码成十进制字符串
    fn amount(value: &serde_json::Value) -> Option<u64> {
        let amount = value.as_i64().or_else(|| value.as_str()?.parse().ok())?;
        u64::try_from(amount).ok()
    }
    pub(crate) fn balance(&self) -> Option<u64> {
        Self::amount(&self.credit_amount)
    }
    pub(crate) fn usable(&self) -> bool {
        let minimum = if self.minimum_usable_credit_amount.is_null() {
            Some(0)
        } else {
            Self::amount(&self.minimum_usable_credit_amount)
        };
        self.balance()
            .zip(minimum)
            .is_some_and(|(balance, minimum)| balance > 0 && balance >= minimum)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelQuota {
    pub(crate) remaining_fraction: Option<serde_json::Number>,
    pub(crate) reset_time: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct QuotaSummary {
    #[serde(default)]
    pub(crate) groups: Vec<QuotaGroup>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuotaGroup {
    #[serde(skip_serializing)]
    pub(crate) description: Option<String>,
    pub(crate) display_name: String,
    // Workspace 的说明性分组可以没有额度桶
    #[serde(default)]
    pub(crate) buckets: Vec<QuotaBucket>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QuotaBucket {
    pub(crate) bucket_id: String,
    pub(crate) display_name: String,
    #[serde(rename = "refreshWindowLabel", alias = "window")]
    pub(crate) window: String,
    #[serde(default)]
    pub(crate) disabled: bool,
    #[serde(flatten)]
    pub(crate) quota: ModelQuota,
}
