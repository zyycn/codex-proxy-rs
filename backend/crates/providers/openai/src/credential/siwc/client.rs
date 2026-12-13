//! SIWC 授权请求、动态注册回调与刷新合同

use chrono::Utc;
use gateway_core::account::OutboundProxy;
use url::Url;
use uuid::Uuid;

use super::super::token_client::{
    OFFICIAL_CODEX_REDIRECT_URI, RefreshFailure, read_bounded_response, token_http_client,
};
use super::grant::{BOOTSTRAP, Error, Grant, SiwcCredential, Tokens, valid_client_id};
use super::identity::Keys;

const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";

impl From<Error> for RefreshFailure {
    fn from(error: Error) -> Self {
        match error {
            Error::Unavailable => Self::Transport {
                message: Some("ChatGPT sign-in service unavailable.".to_owned()),
                source: None,
                upstream: None,
                redacted: true,
            },
            Error::Callback | Error::Rejected | Error::SharingDisabled => Self::InvalidGrant {
                message: Some("ChatGPT authorization requires sign-in.".to_owned()),
                upstream: None,
            },
        }
    }
}

pub(in super::super) fn authorization_url(
    state: &str,
    nonce: &str,
    client_id: Option<&str>,
    agent_name: Option<&str>,
    host_id: Uuid,
    challenge: &str,
) -> Result<String, Error> {
    let mut url = Url::parse("https://auth.openai.com/api/accounts/authorize")
        .map_err(|_| Error::Unavailable)?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client_id.unwrap_or(BOOTSTRAP))
        .append_pair("redirect_uri", OFFICIAL_CODEX_REDIRECT_URI)
        .append_pair("resource", crate::SIWC_RESOURCE)
        .append_pair("scope", SCOPE)
        .append_pair("ext_agent_host_id", &host_id.urn().to_string())
        .append_pair("state", state)
        .append_pair("nonce", nonce)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256");
    if let Some(name) = agent_name {
        url.query_pairs_mut()
            .append_pair("agent_name_hint", name.trim());
    }
    Ok(url.into())
}

pub(in super::super) fn callback_client_id(
    url: &Url,
    previous: Option<&str>,
) -> Result<String, Error> {
    let mut returned = None;
    if &url[..url::Position::AfterPath] != OFFICIAL_CODEX_REDIRECT_URI || url.fragment().is_some() {
        return Err(Error::Callback);
    }
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "error" => return Err(Error::Callback),
            "client_id" if returned.is_none() => returned = Some(value.into_owned()),
            "client_id" => return Err(Error::Callback),
            _ => {}
        }
    }
    returned
        .as_deref()
        .or(previous)
        .filter(|id| valid_client_id(id) && previous.is_none_or(|saved| saved == *id))
        .map(str::to_owned)
        .ok_or(Error::Callback)
}

pub(in super::super) async fn exchange(
    installation_id: &str,
    nonce: &str,
    verifier: &str,
    client_id: String,
    code: &str,
    proxy: Option<&OutboundProxy>,
) -> Result<Grant, Error> {
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", &client_id),
        ("code", code),
        ("code_verifier", verifier),
        ("redirect_uri", OFFICIAL_CODEX_REDIRECT_URI),
        ("resource", crate::SIWC_RESOURCE),
    ];
    let (tokens, keys) = request(&form, proxy).await?;
    let identity = keys.verify(
        tokens.id_token.as_deref().ok_or(Error::Rejected)?,
        &client_id,
        Some(nonce),
    )?;
    let mut grant = tokens.into_grant(installation_id.to_owned(), client_id, identity.sub, None)?;
    grant.email = identity.email;
    Ok(grant)
}

pub(in super::super) async fn refresh(
    data: SiwcCredential,
    proxy: Option<&OutboundProxy>,
) -> Result<Grant, RefreshFailure> {
    if data
        .earliest_refresh_at
        .is_some_and(|time| time > Utc::now())
    {
        return Err(RefreshFailure::RetryableTransport {
            message: "ChatGPT refresh is not available yet.".to_owned(),
            source: None,
            redacted: false,
        });
    }
    let form = [
        ("grant_type", "refresh_token"),
        ("client_id", &data.client_id),
        ("refresh_token", &data.refresh_token),
        ("resource", crate::SIWC_RESOURCE),
    ];
    let (mut tokens, keys) = request(&form, proxy).await?;
    if let Some(token) = &tokens.id_token
        && keys.verify(token, &data.client_id, None)?.sub != data.subject
    {
        return Err(Error::Rejected.into());
    }
    // 上游续期可以省略 ID Token，沿用已有快照，不将其用于本次验签
    tokens.id_token = tokens.id_token.or(data.id_token);
    let mut grant = tokens.into_grant(
        data.installation_id,
        data.client_id,
        data.subject,
        Some(data.scopes),
    )?;
    grant.data.transport = data.transport;
    Ok(grant)
}

async fn request(
    form: &[(&str, &str)],
    proxy: Option<&OutboundProxy>,
) -> Result<(Tokens, Keys), Error> {
    let http = token_http_client(proxy).map_err(|_| Error::Unavailable)?;
    // 在可能消耗一次性授权码或轮换 RT 之前取得验证密钥，避免 JWKS 故障丢失新 RT
    let response = http
        .get("https://auth.openai.com/.well-known/jwks.json")
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| Error::Unavailable)?;
    let (status, body) = read_bounded_response(response)
        .await
        .map_err(|_| Error::Unavailable)?;
    if !status.is_success() {
        return Err(Error::Unavailable);
    }
    let keys = Keys::parse(&body)?;
    let response = http
        .post("https://auth.openai.com/api/accounts/oauth/token")
        .header(reqwest::header::ACCEPT, "application/json")
        .form(form)
        .send()
        .await
        .map_err(|_| Error::Unavailable)?;
    let (status, body) = read_bounded_response(response)
        .await
        .map_err(|_| Error::Unavailable)?;
    if !status.is_success() {
        return Err(Error::from_token_response(&body));
    }
    Ok((
        serde_json::from_slice(&body).map_err(|_| Error::Rejected)?,
        keys,
    ))
}
