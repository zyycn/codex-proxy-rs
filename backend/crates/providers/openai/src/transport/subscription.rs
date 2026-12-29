//! 当前绑定账号的订阅与付款状态安全投影，与令牌有效期和额度状态无关

use std::time::Duration;

use chrono::{DateTime, Utc};

use super::{
    CodexBackendClient, CodexRequestContext, client::read_capped_response_body,
    headers::AccountEndpoint,
};

const MAX_SUBSCRIPTION_BODY_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexSubscription {
    pub starts_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub plan_type: Option<String>,
    pub is_active: Option<bool>,
    pub is_delinquent: Option<bool>,
    pub delinquent_since: Option<DateTime<Utc>>,
    pub grace_ends_at: Option<DateTime<Utc>>,
    pub will_renew: Option<bool>,
    pub billing_period: Option<String>,
    pub billing_currency: Option<String>,
    pub observed_at: DateTime<Utc>,
}

impl CodexBackendClient {
    /// 可选展示查询失败只返回未知；自定义路由的 404 回退也计入同一查询预算
    pub async fn fetch_subscription(
        &self,
        context: CodexRequestContext<'_>,
        account_id: &str,
    ) -> Option<CodexSubscription> {
        if account_id.is_empty() || account_id.len() > 512 {
            return None;
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            let headers = self
                .account_request_headers(AccountEndpoint::Subscription, context)
                .ok()?;
            let request = |base_url: &str| {
                let mut url = reqwest::Url::parse(base_url).ok()?;
                let base_path = url.path().trim_end_matches('/');
                let subscription_path = if base_path.ends_with("/backend-api") {
                    format!("{base_path}/subscriptions")
                } else {
                    "/backend-api/subscriptions".to_owned()
                };
                url.set_path(&subscription_path);
                url.set_query(None);
                url.set_fragment(None);
                url.query_pairs_mut().append_pair("account_id", account_id);
                Some(self.client.get(url).headers(headers.clone()))
            };
            let response = self
                .send_account_request(request(&self.base_url)?, request(&self.official_base_url)?)
                .await
                .ok()?;
            if !response.status().is_success() {
                return None;
            }
            let body = read_capped_response_body(response, MAX_SUBSCRIPTION_BODY_BYTES)
                .await
                .ok()?;
            if body.limit_exceeded() {
                return None;
            }
            let value: serde_json::Value = serde_json::from_str(&body.into_string()).ok()?;
            if let Some(bound) = value.get("account_id").filter(|id| !id.is_null())
                && bound.as_str()? != account_id
            {
                return None;
            }
            let plan_type = optional_short_text(&value, "plan_type");
            let expires_at = match value.get("active_until") {
                None | Some(serde_json::Value::Null) if plan_type.is_some() => None,
                Some(end) => Some(subscription_time(end)?),
                _ => return None,
            };
            Some(CodexSubscription {
                starts_at: value.get("active_start").and_then(subscription_time),
                expires_at,
                plan_type,
                is_active: value.get("is_active").and_then(serde_json::Value::as_bool),
                is_delinquent: value
                    .get("is_delinquent")
                    .and_then(serde_json::Value::as_bool),
                delinquent_since: value
                    .get("became_delinquent_timestamp")
                    .or_else(|| value.get("delinquent_since"))
                    .and_then(subscription_time),
                grace_ends_at: value
                    .get("grace_period_end_timestamp")
                    .or_else(|| value.get("grace_period_ends_at"))
                    .and_then(subscription_time),
                will_renew: value.get("will_renew").and_then(serde_json::Value::as_bool),
                billing_period: optional_short_text(&value, "billing_period"),
                billing_currency: optional_short_text(&value, "billing_currency"),
                observed_at: Utc::now(),
            })
        })
        .await
        .ok()
        .flatten()
    }
}

fn subscription_time(value: &serde_json::Value) -> Option<DateTime<Utc>> {
    if let Some(text) = value.as_str() {
        return DateTime::parse_from_rfc3339(text.trim())
            .ok()
            .map(|t| t.to_utc());
    }
    match value.as_i64()? {
        seconds @ 1_000_000_000..=9_999_999_999 => DateTime::from_timestamp_secs(seconds),
        millis @ 1_000_000_000_000..=9_999_999_999_999 => DateTime::from_timestamp_millis(millis),
        _ => None,
    }
}

fn optional_short_text(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|value| {
            !value.is_empty() && value.len() <= 64 && !value.chars().any(char::is_control)
        })
        .map(str::to_owned)
}
