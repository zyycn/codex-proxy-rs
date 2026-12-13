//! SIWC 注册与授权范围，访问令牌的寿命仅取自交换响应

use super::super::ResponsesTransport;
use chrono::{DateTime, TimeDelta, Utc};
use gateway_admin::model::credential_file::CREDENTIAL_SCHEMA_VERSION;
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime};

pub(super) const BOOTSTRAP: &str = "dynamic_agent_client";

/// 与 Codex 凭据独立；没有可自定义的上游地址、Cookie 或 Codex 账号头
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiwcCredential {
    #[serde(
        default = "ResponsesTransport::oauth_default",
        skip_serializing_if = "ResponsesTransport::is_oauth_default"
    )]
    pub(in super::super) transport: ResponsesTransport,
    pub(in super::super) schema_version: u32,
    pub(in super::super) installation_id: String,
    pub(in super::super) client_id: String,
    pub(in super::super) subject: String,
    pub(in super::super) access_token: String,
    pub(in super::super) refresh_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in super::super) id_token: Option<String>,
    pub(in super::super) scopes: Vec<String>,
    pub(in super::super) earliest_refresh_at: Option<DateTime<Utc>>,
}

impl SiwcCredential {
    pub(in super::super) fn valid(&self) -> bool {
        self.schema_version == CREDENTIAL_SCHEMA_VERSION
            && valid_client_id(&self.client_id)
            && !self.subject.trim().is_empty()
            && !self.subject.chars().any(char::is_control)
            && [&self.access_token, &self.refresh_token]
                .iter()
                .all(|token| !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()))
            && sharing_enabled(&self.scopes)
    }
}

pub(super) fn valid_client_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id != BOOTSTRAP
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub(in super::super) struct Grant {
    pub data: SiwcCredential,
    pub email: Option<String>,
    pub expires_at: SystemTime,
    pub next_refresh_at: Option<SystemTime>,
}

const REFRESH_MARGIN: u64 = 60;

pub(in super::super) fn refresh_due(expires_at: SystemTime, now: SystemTime) -> bool {
    expires_at.duration_since(now).unwrap_or_default() <= Duration::from_secs(REFRESH_MARGIN)
}

#[derive(Debug, Clone, Copy)]
pub(in super::super) enum Error {
    Callback,
    Unavailable,
    Rejected,
    SharingDisabled,
}

impl Error {
    pub(super) fn from_token_response(body: &[u8]) -> Self {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
            return Self::Unavailable;
        };
        // OAuth 错误可能是字符串或结构化 code，不能据正文或 HTTP 状态销毁可续期凭据
        let code = value
            .get("error")
            .and_then(|error| error.as_str().or_else(|| error.get("code")?.as_str()))
            .or_else(|| value.get("code")?.as_str());
        match code {
            Some(
                "invalid_grant"
                | "invalid_refresh_token"
                | "token_expired"
                | "refresh_token_expired"
                | "refresh_token_invalidated"
                | "refresh_token_reused"
                | "invalid_client"
                | "access_denied"
                | "invalid_scope",
            ) => Self::Rejected,
            _ => Self::Unavailable,
        }
    }
}

#[derive(Deserialize)]
pub(in super::super) struct Tokens {
    // 只同意身份登录时允许缺少令牌字段，以便向管理员说明缺少的套餐权限
    #[serde(default)]
    token_type: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_in: i64,
    scope: Option<String>,
    pub id_token: Option<String>,
    earliest_refresh_at: Option<serde_json::Value>,
}

impl Tokens {
    pub(in super::super) fn into_grant(
        self,
        installation_id: String,
        client_id: String,
        subject: String,
        previous_scopes: Option<Vec<String>>,
    ) -> Result<Grant, Error> {
        let scopes = self
            .scope
            .map(|scope| scope.split_ascii_whitespace().map(str::to_owned).collect())
            .or(previous_scopes)
            .ok_or(Error::Rejected)?;
        if !sharing_enabled(&scopes) {
            return Err(Error::SharingDisabled);
        }
        if !self.token_type.eq_ignore_ascii_case("bearer") || self.expires_in <= 0 {
            return Err(Error::Rejected);
        }
        let now = Utc::now();
        let expires_at = TimeDelta::try_seconds(self.expires_in)
            .and_then(|delta| now.checked_add_signed(delta))
            .ok_or(Error::Rejected)?;
        let earliest_refresh_at = self
            .earliest_refresh_at
            .map(|value| {
                value
                    .as_i64()
                    .and_then(|t| DateTime::from_timestamp(t, 0))
                    .or_else(|| value.as_str()?.parse::<DateTime<Utc>>().ok())
                    .ok_or(Error::Rejected)
            })
            .transpose()?;
        let data = SiwcCredential {
            transport: ResponsesTransport::oauth_default(),
            schema_version: CREDENTIAL_SCHEMA_VERSION,
            installation_id,
            client_id,
            subject,
            scopes,
            earliest_refresh_at,
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            id_token: self.id_token,
        };
        if !data.valid() {
            return Err(Error::Rejected);
        }
        // 只持久化最早允许刷新时间，常规提前量随实际到期时间计算，避免提前 401 后等到原到期点
        // 极短令牌至少使用半个生命周期，防止每轮扫描都触发轮换
        let short_token_floor = (self.expires_in < 2 * REFRESH_MARGIN as i64)
            .then(|| expires_at - TimeDelta::seconds(self.expires_in / 2));
        Ok(Grant {
            data,
            email: None,
            expires_at: expires_at.into(),
            next_refresh_at: earliest_refresh_at
                .max(short_token_floor)
                .map(SystemTime::from),
        })
    }
}

fn sharing_enabled(scopes: &[String]) -> bool {
    scopes.iter().any(|s| s == "chatgpt.tokens.use.direct")
        && scopes
            .iter()
            .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic()))
}
