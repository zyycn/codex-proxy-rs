//! Codex 明文 credential JSON 的 schema 校验与日志脱敏边界

use super::api_key::ApiKeyAuthentication;
use crate::transport::{CodexBackendClient, CodexClientResult};
use gateway_admin::model::credential_file::CREDENTIAL_SCHEMA_VERSION;
use gateway_core::account::{PlaintextCredential, ProviderAccount};
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use thiserror::Error;

use super::types::{
    CodexAccountProfile, CodexCookie, CodexCredentialData, CodexCredentialPrincipal,
    CodexOAuthCredentialData, CodexOAuthSecret, RuntimeCodexCookie,
};

const MAX_CREDENTIAL_BYTES: usize = 256 * 1024;
const MAX_COOKIES: usize = 128;

pub(super) struct OAuthRegistration {
    pub installation_id: String,
    pub client_id: Option<String>,
    pub scopes: Option<Vec<String>>,
    pub transport: super::ResponsesTransport,
}

impl OAuthRegistration {
    pub(super) fn new(installation_id: String) -> Self {
        Self {
            installation_id,
            client_id: None,
            scopes: None,
            transport: super::ResponsesTransport::oauth_default(),
        }
    }
}

/// 已解析且只在 Provider 内可见的认证材料
pub struct CodexRuntimeCredential {
    pub transport: super::ResponsesTransport,
    pub authentication: CodexRuntimeAuthentication,
    pub principal: Option<CodexCredentialPrincipal>,
    pub installation_id: String,
    pub cookies: Vec<RuntimeCodexCookie>,
}

impl std::fmt::Debug for CodexRuntimeCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodexRuntimeCredential")
            .field("authentication", &self.authentication)
            .field("principal", &self.principal)
            .field("installation_id", &"<pseudonymous>")
            .field("cookies", &self.cookies)
            .finish()
    }
}

pub enum CodexRuntimeAuthentication {
    OAuth(CodexOAuthSecret),
    Siwc(SecretString),
    ApiKey(ApiKeyAuthentication),
}

impl CodexRuntimeAuthentication {
    pub(crate) const fn api_protocol(&self) -> super::ApiKeyProtocol {
        match self {
            Self::ApiKey(auth) => auth.configuration.protocol,
            Self::OAuth(_) | Self::Siwc(_) => super::ApiKeyProtocol::Responses,
        }
    }

    /// 出口、API 地址与 OAuth 路由声明必须来自同一个被选账号
    pub(crate) fn model_client_for_account(
        &self,
        client: &CodexBackendClient,
        account: &ProviderAccount,
    ) -> CodexClientResult<CodexBackendClient> {
        let client = client.for_account(account)?;
        Ok(match self {
            Self::Siwc(_) => client.with_siwc(),
            Self::ApiKey(auth) => client.with_responses_api_base_url(&auth.configuration.base_url),
            Self::OAuth(secret) => client.with_fedramp_routing(secret.has_fedramp_routing_claim()),
        })
    }

    pub(super) fn access_token(&self) -> Option<&SecretString> {
        match self {
            Self::OAuth(secret) => Some(&secret.access_token),
            Self::Siwc(token) => Some(token),
            Self::ApiKey(_) => None,
        }
    }

    pub fn authorization_header(&self) -> Result<SecretString, CodexCredentialDataError> {
        match self {
            Self::Siwc(token) => Ok(SecretString::from(format!(
                "Bearer {}",
                token.expose_secret()
            ))),
            Self::ApiKey(auth) => Ok(SecretString::from(format!(
                "Bearer {}",
                auth.secret.expose_secret()
            ))),
            Self::OAuth(secret) => Ok(SecretString::from(format!(
                "Bearer {}",
                secret.access_token.expose_secret()
            ))),
        }
    }

    #[must_use]
    pub const fn oauth(&self) -> Option<&CodexOAuthSecret> {
        match self {
            Self::OAuth(secret) => Some(secret),
            Self::ApiKey(_) | Self::Siwc(_) => None,
        }
    }
}

impl std::fmt::Debug for CodexRuntimeAuthentication {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OAuth(secret) => secret.fmt(formatter),
            Self::ApiKey(auth) => auth.fmt(formatter),
            Self::Siwc(_) => formatter.write_str("Siwc([REDACTED])"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CodexCredentialDataError {
    #[error("Codex credential JSON is invalid")]
    Invalid,
    #[error("Codex credential JSON exceeds its size limit")]
    TooLarge,
}

/// 不加密、不解密；只验证 Codex-owned JSON 并做运行时 secret 包装
#[derive(Debug, Default, Clone, Copy)]
pub struct CodexCredentialCodec;

impl CodexCredentialCodec {
    pub fn encode_new(
        secret: &CodexOAuthSecret,
        account: &CodexAccountProfile,
        cookies: Vec<CodexCookie>,
    ) -> Result<PlaintextCredential, CodexCredentialDataError> {
        Self::encode_oauth(
            secret,
            Some(CodexCredentialPrincipal {
                oauth_subject: account.oauth_subject.clone(),
                poid: account.poid.clone(),
            }),
            OAuthRegistration::new(uuid::Uuid::new_v4().to_string()),
            cookies,
        )
    }

    /// 为尚未解析资料的 OAuth 账号编码凭据
    pub(super) fn encode_unresolved(
        secret: &CodexOAuthSecret,
        registration: OAuthRegistration,
    ) -> Result<PlaintextCredential, CodexCredentialDataError> {
        Self::encode_oauth(secret, None, registration, Vec::new())
    }

    fn encode_oauth(
        secret: &CodexOAuthSecret,
        principal: Option<CodexCredentialPrincipal>,
        registration: OAuthRegistration,
        cookies: Vec<CodexCookie>,
    ) -> Result<PlaintextCredential, CodexCredentialDataError> {
        Self::encode_complete(CodexCredentialData::OAuth(CodexOAuthCredentialData {
            schema_version: CREDENTIAL_SCHEMA_VERSION,
            transport: registration.transport,
            principal,
            installation_id: registration.installation_id,
            access_token: secret.access_token.expose_secret().to_owned(),
            refresh_token: secret
                .refresh_token
                .as_ref()
                .map(|value| value.expose_secret().to_owned()),
            id_token: secret
                .id_token
                .as_ref()
                .map(|value| value.expose_secret().to_owned()),
            client_id: registration.client_id,
            scopes: registration.scopes,
            cookies,
        }))
    }

    pub fn encode_complete(
        data: CodexCredentialData,
    ) -> Result<PlaintextCredential, CodexCredentialDataError> {
        validate(&data)?;
        let Value::Object(object) =
            serde_json::to_value(&data).map_err(|_| CodexCredentialDataError::Invalid)?
        else {
            return Err(CodexCredentialDataError::Invalid);
        };
        validate_size(&data, &object)?;
        Ok(PlaintextCredential::new(object))
    }

    pub fn decode(
        credential: &PlaintextCredential,
    ) -> Result<CodexRuntimeCredential, CodexCredentialDataError> {
        Self::decode_complete(credential).map(CodexCredentialData::into_runtime)
    }

    pub fn decode_complete(
        credential: &PlaintextCredential,
    ) -> Result<CodexCredentialData, CodexCredentialDataError> {
        let value = Value::Object(credential.expose_to_provider().clone());
        let data = serde_json::from_value::<CodexCredentialData>(value)
            .map_err(|_| CodexCredentialDataError::Invalid)?;
        validate_size(&data, credential.expose_to_provider())?;
        validate(&data)?;
        Ok(data)
    }

    pub fn preserve_installation_id(
        incoming: &PlaintextCredential,
        existing: &PlaintextCredential,
    ) -> Result<PlaintextCredential, CodexCredentialDataError> {
        let mut incoming = Self::decode_complete(incoming)?;
        let existing = Self::decode_complete(existing)?;
        match (&mut incoming, existing) {
            (CodexCredentialData::OAuth(incoming), CodexCredentialData::OAuth(existing)) => {
                incoming.installation_id = existing.installation_id;
                incoming.transport = existing.transport;
            }
            (CodexCredentialData::ApiKey(incoming), CodexCredentialData::ApiKey(existing)) => {
                incoming.installation_id = existing.installation_id;
            }
            _ => return Err(CodexCredentialDataError::Invalid),
        }
        Self::encode_complete(incoming)
    }
}

impl CodexCredentialData {
    pub(crate) fn transport(&self) -> super::ResponsesTransport {
        match self {
            CodexCredentialData::OAuth(data) => data.transport,
            CodexCredentialData::ApiKey(data) => data.transport,
            CodexCredentialData::Siwc(data) => data.transport,
        }
    }

    pub(super) fn into_runtime(self) -> CodexRuntimeCredential {
        let transport = self.transport();
        let (authentication, principal, installation_id, cookies) = match self {
            CodexCredentialData::Siwc(data) => (
                CodexRuntimeAuthentication::Siwc(SecretString::from(data.access_token)),
                None,
                data.installation_id,
                Vec::new(),
            ),
            CodexCredentialData::ApiKey(data) => (
                CodexRuntimeAuthentication::ApiKey(ApiKeyAuthentication {
                    configuration: data.configuration(),
                    secret: SecretString::from(data.api_key),
                }),
                None,
                data.installation_id,
                Vec::new(),
            ),
            CodexCredentialData::OAuth(data) => (
                CodexRuntimeAuthentication::OAuth(CodexOAuthSecret {
                    access_token: SecretString::from(data.access_token),
                    refresh_token: data.refresh_token.map(SecretString::from),
                    id_token: data.id_token.map(SecretString::from),
                }),
                data.principal,
                data.installation_id,
                data.cookies,
            ),
        };
        CodexRuntimeCredential {
            transport,
            authentication,
            principal,
            installation_id,
            cookies: cookies
                .into_iter()
                .map(|cookie| RuntimeCodexCookie {
                    name: cookie.name,
                    value: SecretString::from(cookie.value),
                    domain: cookie.domain,
                    path: cookie.path,
                    host_only: cookie.host_only,
                    secure: cookie.secure,
                    expires_at: cookie.expires_at,
                })
                .collect(),
        }
    }
}

fn validate_size(
    data: &CodexCredentialData,
    object: &serde_json::Map<String, Value>,
) -> Result<(), CodexCredentialDataError> {
    // 紧凑 JSON 中每项权限多一对引号，SIWC 还需容纳新增的版本字段
    let overhead = match data {
        CodexCredentialData::OAuth(oauth) => 2 * oauth.scopes.as_ref().map_or(0, Vec::len),
        CodexCredentialData::Siwc(siwc) => 2 * siwc.scopes.len() + r#""schema_version":2,"#.len(),
        CodexCredentialData::ApiKey(_) => 0,
    };
    let size = serde_json::to_vec(object)
        .map_err(|_| CodexCredentialDataError::Invalid)?
        .len();
    if size > MAX_CREDENTIAL_BYTES + overhead {
        return Err(CodexCredentialDataError::TooLarge);
    }
    Ok(())
}

fn validate(data: &CodexCredentialData) -> Result<(), CodexCredentialDataError> {
    let (installation_id, cookies) = match data {
        CodexCredentialData::Siwc(data) => {
            return (data.valid() && valid_installation_id(&data.installation_id))
                .then_some(())
                .ok_or(CodexCredentialDataError::Invalid);
        }
        CodexCredentialData::ApiKey(data) => {
            return (data.validate() && valid_installation_id(&data.installation_id))
                .then_some(())
                .ok_or(CodexCredentialDataError::Invalid);
        }
        CodexCredentialData::OAuth(data) => {
            if data.schema_version != CREDENTIAL_SCHEMA_VERSION {
                return Err(CodexCredentialDataError::Invalid);
            }
            (&data.installation_id, &data.cookies)
        }
    };
    if !valid_installation_id(installation_id)
        || cookies.len() > MAX_COOKIES
        || cookies.iter().any(|cookie| {
            cookie.name.is_empty()
                || cookie.name.len() > 256
                || cookie.value.is_empty()
                || cookie.value.len() > 16 * 1024
                || cookie.name.chars().any(char::is_control)
                || cookie.value.chars().any(char::is_control)
                || cookie.domain.chars().any(char::is_control)
                || cookie.path.chars().any(char::is_control)
        })
    {
        return Err(CodexCredentialDataError::Invalid);
    }
    Ok(())
}

fn valid_installation_id(value: &str) -> bool {
    uuid::Uuid::parse_str(value)
        .ok()
        .is_some_and(|uuid| uuid.get_version_num() == 4)
}
