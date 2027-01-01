//! AICode 个人许可证、体验目录、额度与原生生成

use super::{
    Catalog, GenerateMode, Model,
    account::{License, QuotaStatus},
    client::{OAuthSettings, control, send},
    sent, unsent,
};
use gateway_core::{
    engine::middleware::MiddlewareHeader,
    error::{ProviderError, ProviderErrorKind},
    routing::UpstreamModelId,
};
use reqwest::{Client, Response};
use serde::Deserialize;
use std::{collections::BTreeMap, time::Duration};
use url::Url;

pub(crate) struct AiCodeClient {
    pub(super) client: Client,
    pub(super) origin: Url,
    pub(super) settings: std::sync::Arc<OAuthSettings>,
}

#[derive(Deserialize)]
struct Licenses {
    licenses: Vec<License>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    available_experiences: Vec<Experience>,
    #[serde(default)]
    available_models: Vec<Model>,
    #[serde(default)]
    agy_surface_config: serde_json::Map<String, serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Experience {
    name: String,
    model: Model,
    #[serde(default)]
    surface_config: serde_json::Map<String, serde_json::Value>,
}

impl AiCodeClient {
    fn get(&self, action: &str, token: &str) -> reqwest::RequestBuilder {
        let mut url = self.origin.clone();
        url.set_path(&format!("/v1alpha:{action}"));
        self.client
            .get(url)
            .bearer_auth(token)
            .header(reqwest::header::ACCEPT_ENCODING, "gzip")
            .header("x-aicode-account-track", "consumer")
            .timeout(Duration::from_secs(20))
    }

    pub(crate) async fn license(&self, token: &str) -> Result<License, ProviderError> {
        let result: Licenses = control(
            &self.settings.egress,
            self.get("fetchLicenses", token),
            token,
        )
        .await?;
        // 官方客户端读取首个许可证；缺失或无效时不伪造免费套餐。
        result
            .licenses
            .into_iter()
            .next()
            .filter(|license| {
                !license.user_tier.trim().is_empty()
                    && !license.user_tier.chars().any(char::is_control)
            })
            .ok_or_else(|| sent(ProviderErrorKind::Protocol))
    }

    pub(crate) async fn quota(&self, token: &str) -> Result<QuotaStatus, ProviderError> {
        let mut status: QuotaStatus = control(
            &self.settings.egress,
            self.get("fetchQuotaStatus", token),
            token,
        )
        .await?;
        // 上游比例是无 presence 的 proto3 float，省略或 null 均为零。
        // 只补已返回的桶；内部快照中未返回的模型额度仍保持未知。
        for quota in status
            .quota_summary
            .groups
            .iter_mut()
            .flat_map(|group| &mut group.buckets)
            .map(|bucket| &mut bucket.quota)
            .chain(status.buckets.iter_mut().map(|bucket| &mut bucket.quota))
        {
            quota.remaining_fraction.get_or_insert_with(|| 0.into());
        }
        Ok(status)
    }

    pub(crate) async fn catalog(&self, token: &str) -> Result<Catalog, ProviderError> {
        let config: Config =
            control(&self.settings.egress, self.get("fetchConfig", token), token).await?;
        let mut models = BTreeMap::new();
        for experience in config.available_experiences {
            if experience
                .surface_config
                .get("disabled")
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            {
                continue;
            }
            UpstreamModelId::new(&experience.name)
                .map_err(|_| sent(ProviderErrorKind::Protocol))?;
            let mut model = experience.model;
            if !experience.surface_config.is_empty() {
                model
                    .0
                    .insert("surfaceConfig".into(), experience.surface_config.into());
            }
            // AICode 未提供 CountTokens 方法，不能沿用旧资源服务的能力声明。
            model.0.insert(
                "supportedGenerationMethods".into(),
                serde_json::json!(["generateContent"]),
            );
            if models.insert(experience.name, model).is_some() {
                return Err(sent(ProviderErrorKind::Protocol));
            }
        }
        Ok(Catalog {
            route: Default::default(),
            models,
            metadata: serde_json::Map::from_iter([
                ("agySurfaceConfig".into(), config.agy_surface_config.into()),
                (
                    "availableModels".into(),
                    serde_json::to_value(config.available_models)
                        .map_err(|error| sent(ProviderErrorKind::Protocol).with_source(error))?,
                ),
            ]),
        })
    }

    pub(super) async fn experiments(
        &self,
        token: &str,
    ) -> Result<super::routing::Flags, ProviderError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Experiments {
            experiment_config: super::routing::Flags,
        }
        let config: Experiments = control(
            &self.settings.egress,
            self.get("fetchConfig", token)
                .timeout(Duration::from_secs(10)),
            token,
        )
        .await?;
        Ok(config.experiment_config)
    }

    fn post(&self, action: &str, token: &str) -> reqwest::RequestBuilder {
        let mut url = self.origin.clone();
        url.set_path(&format!("/v1alpha:{action}"));
        self.client
            .post(url)
            .bearer_auth(token)
            .header(reqwest::header::ACCEPT_ENCODING, "gzip")
            .header("x-aicode-account-track", "consumer")
    }

    pub(crate) async fn generate(
        &self,
        user_tier: &str,
        model: &str,
        token: &str,
        body: &[u8],
        mode: GenerateMode,
        headers: &[MiddlewareHeader],
    ) -> Result<Response, ProviderError> {
        let request = self.settings.prepare(body, mode, model)?.body;
        let (request_builder, media) = mode.build(|action| self.post(action, token));
        send(
            &self.settings.egress,
            request_builder
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(
                    super::request::aicode_body(
                        &request,
                        model,
                        user_tier,
                        self.settings.use_quota_credits,
                    )?
                    .get()
                    .to_owned(),
                ),
            token,
            headers,
            media,
        )
        .await
    }

    pub(crate) async fn count_tokens(
        &self,
        _token: &str,
        _body: &[u8],
        _headers: &[MiddlewareHeader],
    ) -> Result<Response, ProviderError> {
        Err(unsent(ProviderErrorKind::Unsupported))
    }
}
