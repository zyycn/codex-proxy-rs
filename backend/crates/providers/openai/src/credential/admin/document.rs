//! OpenAI 账号文件解析、代理绑定校验与 CPR 导出，不访问上游

use std::collections::BTreeSet;
use std::fmt;

use chrono::{DateTime, Utc};
use gateway_admin::model::credential_file::{CREDENTIAL_SCHEMA_VERSION, FileAccount};
use gateway_core::account::LoadedCredential;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    CodexCprExportDocument, CodexCredentialAdmin, CodexCredentialAdminError, PROVIDER_NAME,
};
use crate::credential::ResponsesTransport;
use crate::credential::api_key::{
    ApiKeyCredentialData, ApiKeyProtocol, CODEX_AUTHENTICATION_KIND_API_KEY,
};
use crate::credential::codec::{CodexCredentialCodec, OAuthRegistration};
use crate::credential::types::{CODEX_AUTHENTICATION_KIND_OAUTH, CodexCredentialData};

const MAX_BATCH: usize = 200;
const MAX_IMPORT_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;

pub(super) struct ParsedCodexImportAccount {
    pub(super) model_access: Option<gateway_core::account::AccountModelAccess>,
    pub(super) name: Option<String>,
    pub(super) email: Option<String>,
    pub(super) authentication: ParsedCodexAuthentication,
    pub(super) outbound_proxy: Option<gateway_core::account::OutboundProxy>,
}

#[derive(Debug)]
pub(super) enum ParsedCodexAuthentication {
    OAuth(ParsedOAuthAuthentication),
    ApiKey(ApiKeyCredentialData),
}

pub(super) struct ParsedOAuthAuthentication {
    pub(super) registration: Option<OAuthRegistration>,
    pub(super) access_token_expires_at: Option<DateTime<Utc>>,
    pub(super) next_refresh_at: Option<DateTime<Utc>>,
    pub(super) access_token: Option<String>,
    pub(super) refresh_token: Option<String>,
    pub(super) id_token: Option<String>,
}

impl fmt::Debug for ParsedOAuthAuthentication {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuth")
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("id_token", &self.id_token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl fmt::Debug for ParsedCodexImportAccount {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ParsedCodexImportAccount")
            .field("name", &self.name)
            .field("email", &self.email.as_ref().map(|_| "<redacted>"))
            .field("authentication", &self.authentication)
            .finish()
    }
}

impl CodexCredentialAdmin {
    /// 严格输出可被 CPR 导入逻辑直接读取的 canonical 文档
    pub fn format_cpr_export(
        &self,
        items: Vec<LoadedCredential>,
    ) -> Result<CodexCprExportDocument, CodexCredentialAdminError> {
        if items.is_empty() || items.len() > MAX_BATCH {
            return Err(CodexCredentialAdminError::InvalidInput);
        }
        let mut ids = BTreeSet::new();
        let mut accounts = Vec::with_capacity(items.len());
        for item in items {
            let account = item.account;
            if account.provider().as_str() != PROVIDER_NAME || !ids.insert(account.id().clone()) {
                return Err(CodexCredentialAdminError::InvalidInput);
            }
            let data = CodexCredentialCodec::decode_complete(&item.credential)
                .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
            let expires = account.access_token_expires_at().map(DateTime::<Utc>::from);
            let next = account.next_refresh_at().map(DateTime::<Utc>::from);
            let (credentials, connection) = match data {
                CodexCredentialData::ApiKey(data)
                    if account.authentication_kind() == CODEX_AUTHENTICATION_KIND_API_KEY =>
                {
                    (
                        json!({
                            "schemaVersion": data.schema_version,
                            "installationId": data.installation_id,
                            "apiKey": data.api_key,
                        }),
                        Some(json!({
                            "baseUrl": data.base_url,
                            "protocol": data.protocol,
                            "transport": data.transport,
                        })),
                    )
                }
                CodexCredentialData::OAuth(data)
                    if account.authentication_kind() == CODEX_AUTHENTICATION_KIND_OAUTH
                        && account.has_refresh_token() == data.refresh_token.is_some() =>
                {
                    let cookies: Vec<_> = data
                        .cookies
                        .iter()
                        .map(|cookie| {
                            json!({
                                "name": cookie.name,
                                "value": cookie.value,
                                "domain": cookie.domain,
                                "path": cookie.path,
                                "hostOnly": cookie.host_only,
                                "secure": cookie.secure,
                                "expiresAt": cookie.expires_at,
                            })
                        })
                        .collect();
                    let principal = data.principal.map(|p| {
                        json!({
                            "oauthSubject": p.oauth_subject,
                            "poid": p.poid,
                        })
                    });
                    let credentials = json!({
                        "schemaVersion": data.schema_version,
                        "installationId": data.installation_id,
                        "clientId": data.client_id,
                        "accessToken": data.access_token,
                        "refreshToken": data.refresh_token,
                        "idToken": data.id_token,
                        "accessTokenExpiresAt": expires,
                        "nextRefreshAt": next,
                        "scopes": data.scopes,
                        "principal": principal,
                        "cookies": cookies,
                    });
                    (credentials, Some(json!({"transport": data.transport})))
                }
                _ => return Err(CodexCredentialAdminError::InvalidCredential),
            };
            accounts.push(FileAccount::new(&account, credentials, connection));
        }
        Ok(CodexCprExportDocument { accounts })
    }
}

pub(super) fn parse_import_document(
    payload: &Value,
    default_proxy: Option<&gateway_core::account::OutboundProxy>,
) -> Result<Vec<ParsedCodexImportAccount>, CodexCredentialAdminError> {
    if serde_json::to_vec(payload)
        .map_err(|_| CodexCredentialAdminError::InvalidInput)?
        .len()
        > MAX_IMPORT_DOCUMENT_BYTES
    {
        return Err(CodexCredentialAdminError::InvalidInput);
    }
    let payload = payload
        .get("data")
        .filter(|data| data.get("accounts").is_some())
        .unwrap_or(payload);
    let mut accounts = Vec::new();
    for value in import_account_values(payload)? {
        if !is_codex_import_candidate(value) {
            continue;
        }
        let mut account = parse_codex_import_account(value)?;
        account.outbound_proxy = if ["outboundProxyUrl", "outbound_proxy_url", "proxy_key"]
            .iter()
            .any(|field| value.get(field).is_some())
        {
            import_proxy(payload, value)?
        } else {
            default_proxy.cloned()
        };
        accounts.push(account);
    }
    if accounts.is_empty() || accounts.len() > MAX_BATCH {
        return Err(CodexCredentialAdminError::InvalidInput);
    }
    Ok(accounts)
}

fn parse_codex_import_account(
    value: &Value,
) -> Result<ParsedCodexImportAccount, CodexCredentialAdminError> {
    let credentials = value.get("credentials").unwrap_or(value);
    Ok(ParsedCodexImportAccount {
        model_access: value
            .get("modelAccess")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?,
        name: first_string(value, &["name", "label"]),
        email: first_string(value, &["email"]).or_else(|| first_string(credentials, &["email"])),
        authentication: parse_import_authentication(value, credentials)?,
        outbound_proxy: None,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct OAuthFileCredentials {
    schema_version: u32,
    installation_id: String,
    client_id: Option<String>,
    scopes: Option<Vec<String>>,
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    access_token_expires_at: Option<DateTime<Utc>>,
    next_refresh_at: Option<DateTime<Utc>>,
    // 身份与会话快照只供管理员查阅，不能由文件注入到上游请求
    #[serde(rename = "principal")]
    _principal: Option<serde::de::IgnoredAny>,
    #[serde(rename = "cookies")]
    _cookies: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct KeyFileCredentials {
    schema_version: u32,
    installation_id: String,
    api_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct KeyConnection {
    base_url: String,
    protocol: ApiKeyProtocol,
    transport: ResponsesTransport,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OAuthConnection {
    transport: ResponsesTransport,
}

fn parse_file_authentication(
    value: &Value,
) -> Result<ParsedCodexAuthentication, CodexCredentialAdminError> {
    const INVALID: CodexCredentialAdminError = CodexCredentialAdminError::InvalidCredential;
    match value.get("authenticationKind").and_then(Value::as_str) {
        Some(CODEX_AUTHENTICATION_KIND_API_KEY) => {
            let entry = FileAccount::<KeyFileCredentials, KeyConnection>::deserialize(value)
                .map_err(|_| INVALID)?;
            let Some(connection) = entry.connection else {
                return Err(INVALID);
            };
            Ok(ParsedCodexAuthentication::ApiKey(ApiKeyCredentialData {
                schema_version: entry.credentials.schema_version,
                installation_id: entry.credentials.installation_id,
                api_key: entry.credentials.api_key,
                base_url: connection.base_url,
                protocol: connection.protocol,
                transport: connection.transport,
            }))
        }
        Some(CODEX_AUTHENTICATION_KIND_OAUTH) => {
            let entry = FileAccount::<OAuthFileCredentials, OAuthConnection>::deserialize(value)
                .map_err(|_| INVALID)?;
            let Some(connection) = entry.connection else {
                return Err(INVALID);
            };
            let data = entry.credentials;
            if data.schema_version != CREDENTIAL_SCHEMA_VERSION
                || data.access_token.trim().is_empty()
            {
                return Err(INVALID);
            }
            Ok(ParsedCodexAuthentication::OAuth(
                ParsedOAuthAuthentication {
                    registration: Some(OAuthRegistration {
                        installation_id: data.installation_id,
                        client_id: data.client_id,
                        scopes: data.scopes,
                        transport: connection.transport,
                    }),
                    access_token: Some(data.access_token),
                    refresh_token: data.refresh_token,
                    id_token: data.id_token,
                    access_token_expires_at: data.access_token_expires_at,
                    next_refresh_at: data.next_refresh_at,
                },
            ))
        }
        _ => Err(INVALID),
    }
}

fn import_proxy(
    payload: &Value,
    account: &Value,
) -> Result<Option<gateway_core::account::OutboundProxy>, CodexCredentialAdminError> {
    let invalid = || CodexCredentialAdminError::InvalidInput;
    if let Some(value) = account
        .get("outbound_proxy_url")
        .or_else(|| account.get("outboundProxyUrl"))
        .filter(|value| !value.is_null())
    {
        let text = value.as_str().ok_or_else(invalid)?;
        if text.is_empty() {
            return Ok(None);
        }
        return gateway_core::account::OutboundProxy::parse(text)
            .map(Some)
            .map_err(|_| invalid());
    }
    let Some(key) = account.get("proxy_key").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let key = key
        .as_str()
        .filter(|key| !key.is_empty())
        .ok_or_else(invalid)?;
    let proxies = payload
        .get("proxies")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    let mut matches = proxies
        .iter()
        .filter(|proxy| proxy.get("proxy_key").and_then(Value::as_str) == Some(key));
    let proxy = matches.next().ok_or_else(invalid)?;
    if matches.next().is_some()
        || proxy
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|value| value != "active")
        || proxy
            .get("expires_at")
            .is_some_and(|value| !value.is_null())
        || proxy
            .get("fallback_mode")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty() && value != "none")
    {
        return Err(invalid());
    }
    let text = |field| proxy.get(field).and_then(Value::as_str).ok_or_else(invalid);
    let scheme = text("protocol")?;
    // 导入的 SOCKS 代理使用远端 DNS，避免改为本地解析目标地址
    let scheme = if scheme == "socks5" {
        "socks5h"
    } else {
        scheme
    };
    let mut url = url::Url::parse(&format!("{scheme}://localhost")).map_err(|_| invalid())?;
    let host = text("host")?;
    if let Ok(address) = host.parse::<std::net::IpAddr>() {
        url.set_ip_host(address).map_err(|_| invalid())?;
    } else {
        url.set_host(Some(host)).map_err(|_| invalid())?;
    }
    let port = proxy
        .get("port")
        .and_then(Value::as_u64)
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0)
        .ok_or_else(invalid)?;
    url.set_port(Some(port)).map_err(|_| invalid())?;
    url.set_username(proxy.get("username").and_then(Value::as_str).unwrap_or(""))
        .map_err(|_| invalid())?;
    url.set_password(proxy.get("password").and_then(Value::as_str))
        .map_err(|_| invalid())?;
    gateway_core::account::OutboundProxy::parse(url.as_str())
        .map(Some)
        .map_err(|_| invalid())
}

fn import_account_values(payload: &Value) -> Result<Vec<&Value>, CodexCredentialAdminError> {
    if let Some(accounts) = payload.get("accounts") {
        return accounts
            .as_array()
            .map(|accounts| accounts.iter().collect())
            .ok_or(CodexCredentialAdminError::InvalidInput);
    }
    if let Some(accounts) = payload.as_array() {
        return Ok(accounts.iter().collect());
    }
    Ok(vec![payload])
}

fn parse_oauth_import_tokens(
    value: &Value,
) -> Result<ParsedOAuthAuthentication, CodexCredentialAdminError> {
    let mut access_token = None;
    let mut refresh_token = None;
    let mut id_token = None;
    let mut pending = vec![value];
    while let Some(current) = pending.pop() {
        match current {
            Value::Object(object) => {
                for (key, value) in object {
                    let token = match key.as_str() {
                        "accessToken"
                        | "access_token"
                        | "personal_access_token"
                        | "personalAccessToken" => &mut access_token,
                        "refreshToken" | "refresh_token" => &mut refresh_token,
                        "idToken" | "id_token" => &mut id_token,
                        _ => {
                            pending.push(value);
                            continue;
                        }
                    };
                    if let Some(value) = value.as_str() {
                        *token = Some(value.to_owned());
                    }
                }
            }
            Value::Array(values) => pending.extend(values),
            _ => {}
        }
    }
    if access_token.is_none() && refresh_token.is_none() {
        return Err(CodexCredentialAdminError::InvalidCredential);
    }
    Ok(ParsedOAuthAuthentication {
        registration: None,
        access_token_expires_at: None,
        next_refresh_at: None,
        access_token,
        refresh_token,
        id_token,
    })
}

fn is_codex_import_candidate(value: &Value) -> bool {
    let Some(account) = value.as_object() else {
        return false;
    };
    if let Some(provider) = account
        .get("platform")
        .or_else(|| account.get("provider"))
        .and_then(Value::as_str)
    {
        return provider.eq_ignore_ascii_case("openai") || provider.eq_ignore_ascii_case("codex");
    }
    account
        .get("type")
        .and_then(Value::as_str)
        .is_none_or(|kind| {
            kind.eq_ignore_ascii_case("openai")
                || kind.eq_ignore_ascii_case("codex")
                || kind.eq_ignore_ascii_case("oauth")
                || kind.eq_ignore_ascii_case("api_key")
                || kind.eq_ignore_ascii_case("apikey")
        })
}

fn first_string(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| value.get(key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn parse_import_authentication(
    value: &Value,
    credentials: &Value,
) -> Result<ParsedCodexAuthentication, CodexCredentialAdminError> {
    if value.get("authenticationKind").is_some() || credentials.get("schemaVersion").is_some() {
        return parse_file_authentication(value);
    }
    // 显式声明的认证类型必须受支持，不能把其他类型的令牌当作 OAuth 导入
    let explicit = value.get("authentication_kind");
    let kind = explicit
        .or_else(|| value.get("type"))
        .and_then(Value::as_str);
    match kind {
        Some(CODEX_AUTHENTICATION_KIND_API_KEY | "apikey") => {
            parse_api_key_import(value).map(ParsedCodexAuthentication::ApiKey)
        }
        _ if explicit.is_some() && kind != Some(CODEX_AUTHENTICATION_KIND_OAUTH) => {
            Err(CodexCredentialAdminError::InvalidCredential)
        }
        _ => parse_oauth_import_tokens(value).map(ParsedCodexAuthentication::OAuth),
    }
}

fn parse_api_key_import(value: &Value) -> Result<ApiKeyCredentialData, CodexCredentialAdminError> {
    let credentials = value.get("credentials").unwrap_or(value);
    let external = value.get("type").and_then(Value::as_str) == Some("apikey");
    let mut base_url = first_string(credentials, &["base_url"])
        .or_else(|| external.then(|| "https://api.openai.com/v1".to_owned()))
        .ok_or(CodexCredentialAdminError::InvalidInput)?;
    if external {
        if crate::transport::parse_upstream_base_url(&base_url).is_none() {
            return Err(CodexCredentialAdminError::InvalidInput);
        }
        // 外部账号的 base_url 可含服务根、版本前缀或完整 Responses 端点，仅在导入边界归一化
        base_url = base_url.trim_end_matches('/').to_owned();
        if let Some(prefix) = base_url.strip_suffix("/responses") {
            base_url = prefix.to_owned();
        } else if !sub2api_version_suffix(&base_url) {
            base_url.push_str("/v1");
        }
        // 不静默丢失会改变协议、身份请求头或模型映射的外部设置
        for field in [
            "model_mapping",
            "compact_model_mapping",
            "custom_headers",
            "header_overrides",
            "force_model",
            "responses_websockets",
            "api_base_urls",
        ] {
            if credentials.get(field).is_some_and(external_option_enabled) {
                return Err(CodexCredentialAdminError::InvalidInput);
            }
        }
        if credentials
            .get("api_protocol")
            .and_then(Value::as_str)
            .is_some_and(|protocol| !protocol.is_empty() && protocol != "responses")
        {
            return Err(CodexCredentialAdminError::InvalidInput);
        }
        if value
            .get("extra")
            .and_then(Value::as_object)
            .is_some_and(|extra| {
                extra.iter().any(|(key, value)| {
                    (key.starts_with("openai_") || key == "header_overrides")
                        && external_option_enabled(value)
                })
            })
        {
            return Err(CodexCredentialAdminError::InvalidInput);
        }
    }
    let data = ApiKeyCredentialData {
        schema_version: CREDENTIAL_SCHEMA_VERSION,
        installation_id: uuid::Uuid::new_v4().to_string(),
        base_url,
        protocol: credentials
            .get("protocol")
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?
            .unwrap_or_default(),
        api_key: first_string(credentials, &["api_key"])
            .ok_or(CodexCredentialAdminError::InvalidCredential)?,
        transport: credentials
            .get("transport")
            .map(|v| serde_json::from_value(v.clone()))
            .transpose()
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?
            .unwrap_or_default(),
    };
    if !data.validate() {
        return Err(CodexCredentialAdminError::InvalidCredential);
    }
    Ok(data)
}

fn external_option_enabled(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Object(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::String(value) => !matches!(value.as_str(), "" | "off"),
        _ => true,
    }
}

fn sub2api_version_suffix(base_url: &str) -> bool {
    let Some(segment) = base_url.rsplit('/').next() else {
        return false;
    };
    let segment = segment.to_ascii_lowercase();
    let Some(version) = segment.strip_prefix('v') else {
        return false;
    };
    let digits = version.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    let suffix = &version[digits..];
    suffix.is_empty()
        || ["alpha", "beta", "preview"]
            .iter()
            .any(|prefix| suffix.starts_with(prefix))
        || suffix.strip_prefix('.').is_some_and(|minor| {
            !minor.is_empty() && minor.bytes().all(|byte| byte.is_ascii_digit())
        })
}
