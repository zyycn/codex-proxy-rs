//! Desktop 登录设备接口的固定路径、请求身份与有界响应

use std::time::Duration;

use super::{CodexBackendClient, CodexRequestContext, client::read_capped_response_body};
use reqwest::{Method, StatusCode, header::HeaderValue};

pub(crate) enum DeviceRequest<'a> {
    List,
    Revoke(&'a str),
    All,
}

pub(crate) struct DeviceResponse {
    pub status: StatusCode,
    pub body: String,
}

impl CodexBackendClient {
    pub(crate) async fn device_request(
        &self,
        context: CodexRequestContext<'_>,
        device_id: &str,
        operation: DeviceRequest<'_>,
    ) -> Result<DeviceResponse, ()> {
        // Desktop 26.1218.51550 的 Security → CodexRequest → host HTTP fetch
        // Attach-Auth 是 IPC 指令，不是上游头，账号认证直接由 Provider 附加
        let profile = self.profile.snapshot();
        let mut headers = super::headers::build_codex_download_headers(
            &profile,
            context.authorization,
            context.account_id,
        )
        .map_err(|_| ())?;
        for (name, value) in [
            ("x-openai-web-frontend", "codex_webview"),
            ("x-openai-codex-window-type", "electron"),
            (
                "x-openai-codex-desktop-version",
                profile.desktop_version.as_str(),
            ),
            ("x-openai-codex-desktop-build-flavor", "prod"),
            ("oai-language", "en"),
            ("oai-did", device_id),
        ] {
            headers.insert(name, HeaderValue::from_str(value).map_err(|_| ())?);
        }
        let (method, resource, body) = match operation {
            DeviceRequest::List => (Method::GET, "sessions", None),
            DeviceRequest::Revoke(session) => (
                Method::POST,
                "sessions/revoke",
                Some(serde_json::json!({"session_id": session})),
            ),
            DeviceRequest::All => (Method::POST, "logout_all", None),
        };
        let request = |base: &str| {
            let mut url = reqwest::Url::parse(base).map_err(|_| ())?;
            let prefix = url.path().trim_end_matches('/');
            let path = if prefix.ends_with("/backend-api") {
                format!("{prefix}/accounts/{resource}")
            } else {
                format!("/backend-api/accounts/{resource}")
            };
            url.set_path(&path);
            url.set_query(None);
            url.set_fragment(None);
            let request = self
                .client
                .request(method.clone(), url)
                .headers(headers.clone());
            Ok::<_, ()>(match &body {
                Some(body) => request.json(body),
                None => request,
            })
        };
        // 不自动刷新令牌或重放登出，全部操作使用同一凭据快照
        tokio::time::timeout(Duration::from_secs(30), async {
            let response = self
                .send_account_request(request(&self.base_url)?, request(&self.official_base_url)?)
                .await
                .map_err(|_| ())?;
            let status = response.status();
            let json_response = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| {
                    value
                        .split(';')
                        .next()
                        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
                });
            let body = read_capped_response_body(response, 1024 * 1024)
                .await
                .map_err(|_| ())?;
            if body.limit_exceeded() {
                return Err(());
            }
            let body = body.into_string();
            if status.is_success()
                && !body.trim().is_empty()
                && (!json_response || serde_json::from_str::<serde_json::Value>(&body).is_err())
            {
                return Err(());
            }
            Ok(DeviceResponse { status, body })
        })
        .await
        .map_err(|_| ())?
    }
}
