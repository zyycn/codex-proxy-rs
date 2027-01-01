//! GenAI API Key 上游仅使用公开模型路径，不携带 OAuth 资源身份

use super::{
    Catalog, Model,
    client::{control, send},
    failure::{sent, unsent},
};
use gateway_core::{
    account::OutboundProxy,
    engine::middleware::MiddlewareHeader,
    error::{ProviderError, ProviderErrorKind as Kind},
};
use gateway_egress::AccountEgress;
use reqwest::{Client, Response};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashSet},
    time::Duration,
};
use url::Url;

pub(crate) struct GenAiClient {
    client: Client,
    egress: AccountEgress,
    base_url: Url,
}

impl GenAiClient {
    pub(super) fn build_client(proxy: Option<&OutboundProxy>) -> Result<Client, ProviderError> {
        gateway_egress::http_client(proxy)
            .map_err(|e| unsent(Kind::ProviderInfrastructureUnavailable).with_source(e))?
            .use_rustls_tls()
            .read_timeout(Duration::from_secs(600))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|e| {
                unsent(Kind::ProviderInfrastructureUnavailable).with_source(e.without_url())
            })
    }

    pub(super) fn with_client(base_url: Url, client: Client, egress: AccountEgress) -> Self {
        Self {
            client,
            egress,
            base_url,
        }
    }

    fn endpoint(&self, suffix: Option<&str>) -> Result<Url, ProviderError> {
        let mut url = self.base_url.clone();
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|_| unsent(Kind::ProviderInfrastructureUnavailable))?;
            path.pop_if_empty().push("models");
            if let Some(suffix) = suffix {
                path.push(suffix);
            }
        }
        Ok(url)
    }

    pub(crate) async fn catalog(&self, key: &str) -> Result<Catalog, ProviderError> {
        tokio::time::timeout(Duration::from_secs(20), self.fetch_catalog(key))
            .await
            .map_err(|_| sent(Kind::Timeout))?
    }

    async fn fetch_catalog(&self, key: &str) -> Result<Catalog, ProviderError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            #[serde(default)]
            models: Vec<Model>,
            next_page_token: Option<String>,
        }
        let mut models = BTreeMap::new();
        let mut seen = HashSet::new();
        let mut next = None;
        let mut total_bytes = 0usize;
        for _ in 0..100 {
            let mut request = self
                .client
                .get(self.endpoint(None)?)
                .header(gateway_protocol::genai::API_KEY_HEADER, key);
            if let Some(token) = next {
                request = request.query(&[("pageToken", token)]);
            }
            let page: Page = control(&self.egress, request, key).await?;
            for model in page.models {
                total_bytes = total_bytes.saturating_add(
                    serde_json::to_vec(&model)
                        .map_err(|_| sent(Kind::Protocol))?
                        .len(),
                );
                if total_bytes > 8 * 1024 * 1024 {
                    return Err(sent(Kind::MessageTooBig));
                }
                let id = model
                    .0
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|name| name.strip_prefix("models/"))
                    .filter(|id| !id.contains('/'))
                    .ok_or_else(|| sent(Kind::Protocol))?;
                gateway_core::routing::UpstreamModelId::new(id)
                    .map_err(|_| sent(Kind::Protocol))?;
                if model.supports_method("generateContent") || model.supports_method("countTokens")
                {
                    models.insert(id.to_owned(), model);
                }
            }
            next = page.next_page_token.filter(|token| !token.is_empty());
            let Some(token) = &next else {
                return Ok(Catalog {
                    route: Default::default(),
                    models,
                    metadata: Default::default(),
                });
            };
            if !seen.insert(token.clone()) {
                return Err(sent(Kind::Protocol));
            }
        }
        Err(sent(Kind::Protocol))
    }

    pub(crate) async fn execute(
        &self,
        model: &str,
        key: &str,
        body: &[u8],
        action: &str,
        headers: &[MiddlewareHeader],
    ) -> Result<Response, ProviderError> {
        let mut url = self.endpoint(Some(&format!("{model}:{action}")))?;
        let media = if action == "streamGenerateContent" {
            url.query_pairs_mut().append_pair("alt", "sse");
            "text/event-stream"
        } else {
            "application/json"
        };
        send(
            &self.egress,
            self.client
                .post(url)
                .header(gateway_protocol::genai::API_KEY_HEADER, key)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::ACCEPT, media)
                .body(body.to_vec()),
            key,
            headers,
            media,
        )
        .await
    }
}
