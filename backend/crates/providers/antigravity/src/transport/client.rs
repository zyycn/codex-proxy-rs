//! AICode 原生 HTTP 请求与公共模型目录

use gateway_core::{
    account::OutboundProxy,
    error::{ProviderError, ProviderErrorKind as Kind},
};
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{json, value::RawValue};
use std::{collections::BTreeMap, time::Duration};
use url::Url;

use super::failure::{network, sent, successful, unsent};
use crate::profile::ClientProfile;
use gateway_core::engine::middleware::MiddlewareHeader;
// Desktop 独立搜索使用固定任务指令，常规生成使用账号画像
static SEARCH_INSTRUCTION: std::sync::LazyLock<&RawValue> = std::sync::LazyLock::new(|| {
    serde_json::from_str(r#"{"parts":[{"text":"Search the web for the query and return a concise answer grounded in the sources."}]}"#).expect("valid static search instruction")
});

const GENERATION_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_CONTROL_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(crate) struct Catalog {
    pub(crate) models: BTreeMap<String, Model>,
    #[serde(flatten)]
    pub(crate) metadata: serde_json::Map<String, serde_json::Value>,
}

impl Catalog {
    pub(crate) fn discovery_order(&self) -> Option<BTreeMap<String, usize>> {
        let surface = self.metadata.get("agySurfaceConfig")?;
        let mut order = BTreeMap::new();
        for group in [
            "agentExperiences",
            "tieredFlashLiteExperiences",
            "tieredFlashExperiences",
            "tieredProExperiences",
            "imageGenerationExperiences",
        ] {
            for id in surface
                .get(group)
                .and_then(|g| g.get("experienceNames"))
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .filter(|id| self.models.contains_key(*id))
            {
                let index = order.len();
                order.entry(id.to_owned()).or_insert(index);
            }
        }
        Some(order)
    }

    pub(crate) fn web_search_model(&self) -> Option<&str> {
        self.metadata
            .get("agySurfaceConfig")?
            .get("webSearchExperiences")?
            .get("experienceNames")?
            .as_array()?
            .iter()
            .filter_map(serde_json::Value::as_str)
            .find(|id| self.models.contains_key(*id))
    }
}

/// 模型对象完整保存，业务读取必要事实时不改变目录正文
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Model(pub(crate) serde_json::Map<String, serde_json::Value>);

impl Model {
    pub(crate) fn thinking_level(&self) -> Option<&str> {
        self.0
            .get("generationConfig")?
            .pointer("/thinkingConfig/thinkingLevel")?
            .as_str()
            .map(str::trim)
            .filter(|level| {
                !level.is_empty() && level.len() <= 64 && !level.chars().any(char::is_control)
            })
    }

    pub(crate) fn name(&self) -> &str {
        self.0
            .get("displayName")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
    }

    pub(crate) fn max_output_tokens(&self) -> Option<u64> {
        self.0
            .get("outputTokenLimit")
            .and_then(serde_json::Value::as_u64)
            .filter(|n| *n > 0)
    }

    pub(crate) fn supports_method(&self, method: &str) -> bool {
        self.0
            .get("supportedGenerationMethods")
            .is_none_or(|methods| {
                methods.as_array().is_some_and(|methods| {
                    methods.iter().any(|value| value.as_str() == Some(method))
                })
            })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GenerateMode {
    Json,
    Stream,
    WebSearch,
    Chat { stream: bool },
}

impl From<bool> for GenerateMode {
    fn from(stream: bool) -> Self {
        if stream { Self::Stream } else { Self::Json }
    }
}

pub(crate) struct AiCodeClient {
    pub(super) client: Client,
    pub(super) origin: Url,
    system_instruction: Box<RawValue>,
    use_quota_credits: bool,
}

impl AiCodeClient {
    pub(crate) fn new(
        origin: &Url,
        proxy: Option<&OutboundProxy>,
        profile: &ClientProfile,
    ) -> Result<Self, ProviderError> {
        Self::with_client(origin, Self::build_client(proxy, profile)?, profile, false)
    }

    pub(super) fn build_client(
        proxy: Option<&OutboundProxy>,
        profile: &ClientProfile,
    ) -> Result<Client, ProviderError> {
        let builder = gateway_egress::http_client(proxy)
            .map_err(|e| unsent(Kind::ProviderInfrastructureUnavailable).with_source(e))?
            // 官方 AGY 使用 HTTP/1.1；显式选择 TLS 后端，避免工作区 feature 合并切到系统 TLS
            .use_rustls_tls()
            .http1_only()
            .http1_title_case_headers()
            .pool_max_idle_per_host(100)
            .read_timeout(GENERATION_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never());
        let builder = if profile.passthrough {
            builder
        } else {
            builder.user_agent(profile.user_agent())
        };
        builder.build().map_err(|e| {
            unsent(Kind::ProviderInfrastructureUnavailable).with_source(e.without_url())
        })
    }

    pub(super) fn with_client(
        origin: &Url,
        client: Client,
        profile: &ClientProfile,
        use_quota_credits: bool,
    ) -> Result<Self, ProviderError> {
        Ok(Self {
            client,
            origin: origin.clone(),
            use_quota_credits,
            system_instruction: RawValue::from_string(
                json!({"parts":[{"text":profile.system_prompt}]}).to_string(),
            )
            .map_err(|e| unsent(Kind::ProviderInfrastructureUnavailable).with_source(e))?,
        })
    }

    pub(super) fn post(&self, action: &str, token: &str) -> reqwest::RequestBuilder {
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
        let instruction = match mode {
            GenerateMode::WebSearch => Some(*SEARCH_INSTRUCTION),
            GenerateMode::Chat { .. } => None,
            GenerateMode::Json | GenerateMode::Stream => Some(self.system_instruction.as_ref()),
        };
        let prepared = super::request::request_body(body, instruction, (mode, model))?;
        let request = if matches!(mode, GenerateMode::Json | GenerateMode::Stream)
            && model.starts_with("claude-")
        {
            super::tool_ids::repair(prepared.body)
                .map_err(|error| unsent(Kind::InvalidRequest).with_source(error))?
        } else {
            prepared.body
        };
        let (request_builder, media) = if matches!(
            mode,
            GenerateMode::Stream | GenerateMode::Chat { stream: true }
        ) {
            (
                self.post("streamGenerateContent", token)
                    .query(&[("alt", "sse")]),
                "text/event-stream",
            )
        } else {
            (
                self.post("generateContent", token)
                    .timeout(GENERATION_TIMEOUT),
                "application/json",
            )
        };
        send(
            request_builder
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(
                    super::request::aicode_body(
                        &request,
                        model,
                        user_tier,
                        self.use_quota_credits,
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
        Err(unsent(Kind::Unsupported))
    }
}

pub(super) async fn send(
    mut send: reqwest::RequestBuilder,
    token: &str,
    headers: &[MiddlewareHeader],
    media: &str,
) -> Result<Response, ProviderError> {
    for header in headers {
        let name = reqwest::header::HeaderName::from_bytes(header.name().as_bytes())
            .map_err(|e| unsent(Kind::InvalidRequest).with_source(e))?;
        let value = reqwest::header::HeaderValue::from_bytes(header.value())
            .map_err(|e| unsent(Kind::InvalidRequest).with_source(e))?;
        send = send.header(name, value);
    }
    let response = send.send().await.map_err(network)?;
    let response = successful(super::response::decode(response), token).await?;
    if !response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(media))
    {
        return Err(sent(Kind::Protocol));
    }
    Ok(response)
}
pub(super) async fn control<T: DeserializeOwned>(
    request: reqwest::RequestBuilder,
    token: &str,
) -> Result<T, ProviderError> {
    let mut response = successful(
        super::response::decode(request.send().await.map_err(network)?),
        token,
    )
    .await?;
    let mut data = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| sent(Kind::Transport).with_source(e.without_url()))?
    {
        if data.len().saturating_add(chunk.len()) > MAX_CONTROL_RESPONSE_BYTES {
            return Err(sent(Kind::MessageTooBig));
        }
        data.extend_from_slice(&chunk);
    }
    let document: serde_json::Value =
        serde_json::from_slice(&data).map_err(|e| sent(Kind::Protocol).with_source(e))?;
    if super::failure::google_error(&document).is_some_and(serde_json::Value::is_object) {
        return Err(super::failure::body_error(
            None,
            &String::from_utf8_lossy(&data),
            token,
        ));
    }
    serde_json::from_value(document).map_err(|e| sent(Kind::Protocol).with_source(e))
}
