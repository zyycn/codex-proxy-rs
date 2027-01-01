//! Responses HTTP、换号重试与只读管理查询，核对响应头、终态正文和用量

use std::time::Instant;

use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde_json::{Value, json};

use super::{Check, Scenario, Target, Verify, status};
use crate::metrics::Timing;

impl Scenario {
    pub(crate) async fn send_http(
        self,
        target: &Target,
        session: &HeaderValue,
        serial: u64,
        disconnect: bool,
        start: Instant,
    ) -> Check<Timing> {
        let id = format!("{}_{serial}", target.plan.run);
        match self {
            Self::Admin => return target.dashboard().await,
            Self::PluginHttp | Self::PluginSse => {
                return target
                    .echo(&id, self == Self::PluginSse, disconnect, start)
                    .await;
            }
            Self::PluginJob => return target.job(&id).await,
            Self::Http
            | Self::Retry
            | Self::MiddlewareTimeout
            | Self::Sse
            | Self::PluginGenerate => {}
            Self::Ws | Self::PluginWs | Self::Mixed => return Err("invalid_http_scenario".into()),
        }
        let config = &target.plan.config;
        let (model, expected) = if self == Self::PluginGenerate {
            target.plugin_model()
        } else {
            (config.model.clone(), config.model.as_str())
        };
        let verify = Verify::new(config, expected, &id, start, disconnect);
        let stream = matches!(self, Self::Sse | Self::PluginGenerate);
        let mut input = id;
        if config.large_input {
            input.extend(std::iter::repeat_n(
                'x',
                crate::upstream::LARGE_INPUT - input.len(),
            ));
        }
        let body = json!({"model":model,"input":input,"stream":stream});
        let response = target
            .http
            .post(format!("{}/v1/responses", target.gateway))
            .header(AUTHORIZATION, target.auth.clone())
            .header("session-id", session)
            .json(&body)
            .send()
            .await
            .map_err(|_| "http_send")?;
        if self == Self::MiddlewareTimeout {
            status(&response, 502, "application/json")?;
            let failure: Value = response.json().await.map_err(|_| "invalid_json")?;
            if failure["error"]["type"] != "middleware_error" {
                return Err("unexpected_middleware_error".into());
            }
            return Ok(Timing::default());
        }
        if !stream {
            status(&response, 200, "application/json")?;
            verify.response(&response.json().await.map_err(|_| "invalid_json")?)?;
            Ok(Timing::default())
        } else {
            status(&response, 200, "text/event-stream")?;
            verify.sse(response).await
        }
    }
}

impl Target {
    async fn dashboard(&self) -> Check<Timing> {
        let cookie = self.admin_cookie.as_ref().ok_or("missing_cookie")?;
        let response = self
            .http
            .get(format!("{}/api/admin/dashboard/summary", self.gateway))
            .header(reqwest::header::COOKIE, cookie)
            .send()
            .await
            .map_err(|_| "admin_send")?;
        status(&response, 200, "application/json")?;
        let summary: Value = response.json().await.map_err(|_| "invalid_json")?;
        if summary["code"] != 200 || !summary["data"].is_object() {
            return Err("invalid_summary".into());
        }
        Ok(Timing::default())
    }
}
