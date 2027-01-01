//! 个人 OAuth 的账号发现、迁移开关与推理选路，目录和项目随凭据版本一起冻结

use super::{
    AiCodeClient, Catalog, GenerateMode,
    account::{License, Tier},
    cloud_code::CloudCodeClient,
    unsent,
};
use gateway_core::{
    engine::middleware::MiddlewareHeader,
    error::{ProviderError, ProviderErrorKind as Kind},
};
use serde::{Deserialize, Serialize};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum Route {
    // 已存的 AICode 目录在下次成功刷新前继续按其原始协议使用
    #[default]
    AiCode,
    Project {
        project: String,
        // 仅使用当前发现周期确认的许可证，避免迁移后沿用 Cloud Code 的旧套餐
        prediction_tier: Option<String>,
    },
}

impl Route {
    pub(crate) fn is_projectless(&self) -> bool {
        matches!(self, Self::AiCode)
    }

    pub(crate) fn project(&self) -> Option<&str> {
        match self {
            Self::Project { project, .. } => Some(project),
            Self::AiCode => None,
        }
    }

    pub(crate) fn replay_scope(&self, origin: &str) -> String {
        match self {
            Self::Project {
                project,
                prediction_tier,
            } => format!("{origin}/{project}/{}", prediction_tier.is_some()),
            Self::AiCode => origin.to_owned(),
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Flags {
    #[serde(alias = "experimentFlags", default)]
    flags: Vec<Flag>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Flag {
    name: String,
    bool_value: Option<bool>,
}

impl Flags {
    fn enabled(&self, name: &str) -> Option<bool> {
        self.flags.iter().find(|flag| flag.name == name)?.bool_value
    }
}

// 与连接池共用账号、凭据版本、代理和客户端身份边界，不把短暂拒绝固化到目录
#[derive(Clone, Default)]
pub(super) struct ScopeCooldown(Arc<Mutex<Option<Instant>>>);

impl ScopeCooldown {
    fn active(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some_and(|until| until > Instant::now())
    }

    fn rejected(&self, error: &ProviderError) -> bool {
        if error.upstream_status() != Some(403)
            || !error
                .upstream_code()
                .is_some_and(|code| code.as_str() == "ACCESS_TOKEN_SCOPE_INSUFFICIENT")
        {
            return false;
        }
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(Instant::now() + Duration::from_secs(300));
        true
    }
}

pub(crate) struct Generation<'a> {
    pub(crate) model: &'a str,
    pub(crate) token: &'a str,
    pub(crate) body: &'a [u8],
    pub(crate) mode: GenerateMode,
    pub(crate) headers: &'a [MiddlewareHeader],
}

pub(crate) struct Discovery {
    pub(crate) route: Route,
    pub(crate) plan: (Option<Tier>, Option<String>),
}

pub(crate) struct OAuthClient {
    pub(crate) aicode: AiCodeClient,
    pub(crate) cloud: CloudCodeClient,
    cooldown: ScopeCooldown,
}

impl OAuthClient {
    pub(super) fn new(
        base: &url::Url,
        client: reqwest::Client,
        egress: gateway_egress::AccountEgress,
        profile: &crate::profile::ClientProfile,
        credits: bool,
        cooldown: ScopeCooldown,
    ) -> Result<Self, ProviderError> {
        let settings = Arc::new(super::client::OAuthSettings::new(egress, profile, credits)?);
        let mut origin = base.clone();
        // 内置注册固定两处资源地址，回环测试沿用注入的同一资源服务
        if origin.host_str() == Some("aicode.googleapis.com") {
            origin
                .set_host(Some("daily-cloudcode-pa.googleapis.com"))
                .map_err(|e| unsent(Kind::ProviderInfrastructureUnavailable).with_source(e))?;
        }
        let aicode = AiCodeClient {
            client: client.clone(),
            origin: base.clone(),
            settings: settings.clone(),
        };
        let cloud = CloudCodeClient {
            client,
            origin,
            client_kind: profile.client,
            settings,
        };
        Ok(Self {
            aicode,
            cloud,
            cooldown,
        })
    }

    async fn flags(&self, token: &str, project: &str) -> Result<Flags, ProviderError> {
        if !self.cooldown.active() {
            match self.aicode.experiments(token).await {
                Ok(flags) if flags.enabled("use-aicode-mendel") != Some(false) => return Ok(flags),
                Err(error)
                    if super::account_rejection(&error).is_some()
                        || matches!(error.kind(), Kind::Unauthorized | Kind::NoEligibleAccount) =>
                {
                    return Err(error);
                }
                Err(error) => {
                    self.cooldown.rejected(&error);
                }
                _ => {}
            }
        }
        // 实验系统不可用时保留项目的正式通道，账号拒绝仍由凭据服务处理
        match self.cloud.experiments(token, project).await {
            Err(error)
                if super::account_rejection(&error).is_none()
                    && !matches!(error.kind(), Kind::Unauthorized | Kind::NoEligibleAccount) =>
            {
                Ok(Flags { flags: Vec::new() })
            }
            other => other,
        }
    }

    pub(crate) async fn discover(
        &self,
        token: &str,
        refresh_plan: bool,
    ) -> Result<Discovery, ProviderError> {
        let mut info = self.cloud.account_info(token).await?;
        let Some(project) = info.project.take() else {
            // 未分配项目时只允许已有的个人许可证路径，不能查询或发布全局目录
            return Ok(Discovery {
                route: Route::AiCode,
                plan: (None, None),
            });
        };
        let flags = self.flags(token, &project).await?;
        let prediction = flags.enabled("enable-inference-traffic-migration") == Some(true);
        let licenses = flags.enabled("use-aicode-fetch-licenses") == Some(true);
        let (mut tier, mut description) = info.tier();
        let mut prediction_tier = None;
        if (prediction || (refresh_plan && licenses)) && !self.cooldown.active() {
            match self.aicode.license(token).await {
                Ok(License {
                    user_tier,
                    tier_display_name,
                }) => {
                    if prediction {
                        prediction_tier = Some(user_tier.clone());
                    }
                    description = Some(tier_display_name.clone());
                    tier = Some(Tier {
                        id: user_tier,
                        name: tier_display_name,
                        available_credits: tier.map(|t| t.available_credits).unwrap_or_default(),
                    });
                }
                Err(error) if self.cooldown.rejected(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Discovery {
            route: Route::Project {
                project,
                prediction_tier,
            },
            plan: (tier, description),
        })
    }

    pub(crate) async fn catalog(
        &self,
        token: &str,
        route: &Route,
    ) -> Result<Catalog, ProviderError> {
        let Some(project) = route.project() else {
            return self.aicode.catalog(token).await;
        };
        let mut catalog = self.cloud.catalog_for_project(token, project).await?;
        catalog.route = route.clone();
        Ok(catalog)
    }

    pub(crate) async fn count_tokens(
        &self,
        route: &Route,
        token: &str,
        body: &[u8],
        headers: &[MiddlewareHeader],
    ) -> Result<reqwest::Response, ProviderError> {
        match route {
            Route::Project { .. } => self.cloud.count_tokens(token, body, headers).await,
            Route::AiCode => self.aicode.count_tokens(token, body, headers).await,
        }
    }

    pub(crate) async fn generate(
        &self,
        route: &Route,
        tier: Option<&str>,
        input: Generation<'_>,
    ) -> Result<super::UpstreamResponse, ProviderError> {
        let aicode = async |tier: &str| {
            self.aicode
                .generate(
                    tier,
                    input.model,
                    input.token,
                    input.body,
                    input.mode,
                    input.headers,
                )
                .await
                .map(super::UpstreamResponse::Native)
        };
        let Route::Project {
            project,
            prediction_tier,
        } = route
        else {
            let license;
            let tier = match tier.filter(|t| !t.trim().is_empty()) {
                Some(tier) => tier,
                None => {
                    license = self.aicode.license(input.token).await?;
                    &license.user_tier
                }
            };
            return aicode(tier).await;
        };
        if let Some(tier) = prediction_tier
            && !self.cooldown.active()
        {
            match aicode(tier).await {
                // 仅限开流或普通请求明确拒绝授权范围，交付响应后不再重放
                Err(error) if self.cooldown.rejected(&error) => {}
                other => return other,
            }
        }
        self.cloud
            .generate(project, &input)
            .await
            .map(super::UpstreamResponse::Cloud)
    }
}
