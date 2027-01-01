//! Cloud Code 账号、项目目录、额度、生成和计数封套

use super::{
    Catalog,
    account::{QuotaSummary, Tier},
    client::control,
    sent,
};
use crate::profile::ClientKind;
use gateway_core::{
    error::{ProviderError, ProviderErrorKind},
    routing::UpstreamModelId,
};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

pub(crate) struct CloudCodeClient {
    pub(super) client: reqwest::Client,
    pub(super) origin: url::Url,
    pub(super) client_kind: ClientKind,
    pub(super) settings: std::sync::Arc<super::client::OAuthSettings>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AccountInfo {
    #[serde(rename = "cloudaicompanionProject")]
    pub(crate) project: Option<String>,
    pub(crate) paid_tier: Option<PaidTier>,
    pub(crate) current_tier: Option<Tier>,
}

#[derive(Deserialize)]
pub(crate) struct PaidTier {
    #[serde(flatten)]
    pub(crate) tier: Tier,
    pub(crate) description: Option<String>,
}

impl AccountInfo {
    pub(super) fn tier(self) -> (Option<Tier>, Option<String>) {
        match self.paid_tier {
            Some(paid) if !paid.tier.id.trim().is_empty() || self.current_tier.is_none() => {
                (Some(paid.tier), paid.description)
            }
            _ => (self.current_tier, None),
        }
    }
}

impl CloudCodeClient {
    fn post(&self, action: &str, token: &str) -> reqwest::RequestBuilder {
        let mut url = self.origin.clone();
        url.set_path(&format!("/v1internal:{action}"));
        self.client
            .post(url)
            .bearer_auth(token)
            .header(reqwest::header::ACCEPT_ENCODING, "gzip")
            // 统一 OAuth 须显式选择个人套餐，否则 Cloud Code 按 GCP 条款判断资格
            .header("x-aicode-account-track", "consumer")
    }

    fn metadata(&self) -> serde_json::Value {
        match self.client_kind {
            ClientKind::Cli => json!({"ideType": "ANTIGRAVITY"}),
            ClientKind::Desktop => json!({}),
        }
    }

    pub(super) async fn experiments(
        &self,
        token: &str,
        project: &str,
    ) -> Result<super::routing::Flags, ProviderError> {
        control(
            &self.settings.egress,
            self.post("listExperiments", token)
                .timeout(Duration::from_secs(10))
                .json(&json!({"project":project, "metadata":self.metadata()})),
            token,
        )
        .await
    }

    pub(crate) async fn account_info(&self, token: &str) -> Result<AccountInfo, ProviderError> {
        let info: AccountInfo = control(
            &self.settings.egress,
            self.post("loadCodeAssist", token)
                .timeout(Duration::from_secs(15))
                .json(&json!({"metadata": self.metadata()})),
            token,
        )
        .await?;
        // 未获分配项目时上游可省略该字段，已返回的项目仍须有效
        if info.project.as_ref().is_some_and(|project| {
            project.trim().is_empty()
                || project.len() > 255
                || project.chars().any(char::is_control)
        }) {
            return Err(sent(ProviderErrorKind::Protocol));
        }
        Ok(info)
    }

    pub(crate) async fn catalog_for_project(
        &self,
        token: &str,
        project: &str,
    ) -> Result<Catalog, ProviderError> {
        let catalog: Catalog = control(
            &self.settings.egress,
            self.post("fetchAvailableModels", token)
                .timeout(Duration::from_secs(20))
                .json(&json!({"project": project})),
            token,
        )
        .await?;
        if catalog
            .models
            .keys()
            .any(|id| UpstreamModelId::new(id).is_err())
        {
            return Err(sent(ProviderErrorKind::Protocol));
        }
        Ok(catalog)
    }

    pub(crate) async fn quota_summary(
        &self,
        token: &str,
        project: &str,
    ) -> Result<QuotaSummary, ProviderError> {
        control(
            &self.settings.egress,
            self.post("retrieveUserQuotaSummary", token)
                .timeout(Duration::from_secs(15))
                .json(&json!({"project": project})),
            token,
        )
        .await
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Envelope<'a> {
    project: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<String>,
    model: &'a str,
    user_agent: &'static str,
    request_type: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled_credit_types: Option<[&'static str; 1]>,
    request: &'a serde_json::value::RawValue,
}

impl CloudCodeClient {
    pub(super) async fn generate(
        &self,
        project: &str,
        input: &super::Generation<'_>,
    ) -> Result<reqwest::Response, ProviderError> {
        use super::GenerateMode;
        let prepared = self.settings.prepare(input.body, input.mode, input.model)?;
        let (builder, media) = input.mode.build(|action| self.post(action, input.token));
        super::client::send(
            &self.settings.egress,
            builder.json(&Envelope {
                project,
                request_id: prepared.request_id,
                model: input.model,
                user_agent: "antigravity",
                request_type: if input.mode == GenerateMode::WebSearch {
                    "web_search"
                } else {
                    "agent"
                },
                enabled_credit_types: self
                    .settings
                    .use_quota_credits
                    .then_some([super::account::GOOGLE_ONE_AI]),
                request: &prepared.body,
            }),
            input.token,
            input.headers,
            media,
        )
        .await
    }

    pub(super) async fn count_tokens(
        &self,
        token: &str,
        body: &[u8],
        headers: &[gateway_core::engine::middleware::MiddlewareHeader],
    ) -> Result<reqwest::Response, ProviderError> {
        // 计数封套只接受 Vertex CountTokensRequest，没有项目和生成控制字段
        #[derive(serde::Serialize)]
        struct Count<'a> {
            request: &'a serde_json::value::RawValue,
        }
        let request =
            super::request::request_body(body, Some(&self.settings.system_instruction), None)?;
        super::client::send(
            &self.settings.egress,
            self.post("countTokens", token)
                .timeout(super::client::GENERATION_TIMEOUT)
                .json(&Count {
                    request: &request.body,
                }),
            token,
            headers,
            "application/json",
        )
        .await
    }
}
