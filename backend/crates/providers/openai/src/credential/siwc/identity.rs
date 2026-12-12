//! 只信任 OpenAI 签发给当前注册应用的 ID Token，访问令牌始终按不透明值处理

use jsonwebtoken::{
    Algorithm, DecodingKey, Validation, decode, decode_header, get_current_timestamp,
};
use serde::Deserialize;
use subtle::ConstantTimeEq;

use super::grant::Error;

const ISSUER: &str = "https://auth.openai.com";

#[derive(Deserialize)]
pub(super) struct Keys {
    keys: Vec<Key>,
}

#[derive(Deserialize)]
struct Key {
    kid: Option<String>,
    kty: String,
    alg: Option<String>,
    #[serde(rename = "use")]
    usage: Option<String>,
    key_ops: Option<Vec<String>>,
    n: Option<String>,
    e: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    Single(String),
    Multiple(Vec<String>),
}

#[derive(Deserialize)]
pub(super) struct Identity {
    pub sub: String,
    pub email: Option<String>,
    aud: Audience,
    azp: Option<String>,
    nonce: Option<String>,
    iat: u64,
}

impl Keys {
    pub(super) fn parse(body: &[u8]) -> Result<Self, Error> {
        let keys: Self = serde_json::from_slice(body).map_err(|_| Error::Unavailable)?;
        if !keys
            .keys
            .iter()
            .any(|key| key.kty == "RSA" && key.kid.is_some() && key.n.is_some() && key.e.is_some())
        {
            return Err(Error::Unavailable);
        }
        Ok(keys)
    }

    pub(super) fn verify(
        &self,
        token: &str,
        client_id: &str,
        nonce: Option<&str>,
    ) -> Result<Identity, Error> {
        let header = decode_header(token).map_err(|_| Error::Rejected)?;
        if header.alg != Algorithm::RS256 || header.crit.is_some() {
            return Err(Error::Rejected);
        }
        let kid = header
            .kid
            .filter(|v| !v.is_empty())
            .ok_or(Error::Rejected)?;
        let mut matching = self.keys.iter().filter(|key| {
            key.kid.as_ref() == Some(&kid)
                && key.kty == "RSA"
                && key.alg.as_deref().is_none_or(|alg| alg == "RS256")
                && key.usage.as_deref().is_none_or(|usage| usage == "sig")
                && key
                    .key_ops
                    .as_ref()
                    .is_none_or(|ops| ops.iter().any(|op| op == "verify"))
        });
        let key = matching.next().ok_or(Error::Unavailable)?;
        if matching.next().is_some() {
            return Err(Error::Unavailable);
        }
        let key = DecodingKey::from_rsa_components(
            key.n.as_deref().ok_or(Error::Unavailable)?,
            key.e.as_deref().ok_or(Error::Unavailable)?,
        )
        .map_err(|_| Error::Unavailable)?;
        let mut validation = Validation::new(Algorithm::RS256);
        validation.leeway = 5;
        validation.validate_nbf = true;
        validation.set_issuer(&[ISSUER]);
        validation.set_audience(&[client_id]);
        validation.set_required_spec_claims(&["iss", "aud", "exp", "sub"]);
        let identity = decode::<Identity>(token, &key, &validation)
            .map_err(|_| Error::Rejected)?
            .claims;
        let authorized = match &identity.aud {
            Audience::Single(id) => id == client_id,
            Audience::Multiple(ids) => {
                ids.iter().any(|id| id == client_id) && (ids.len() == 1 || identity.azp.is_some())
            }
        };
        if !authorized
            || identity.azp.as_deref().is_some_and(|id| id != client_id)
            || identity.sub.trim().is_empty()
            || identity.sub.chars().any(char::is_control)
            || identity.iat > get_current_timestamp() + 5
            || nonce.is_some_and(|expected| {
                !identity
                    .nonce
                    .as_deref()
                    .is_some_and(|actual| bool::from(actual.as_bytes().ct_eq(expected.as_bytes())))
            })
        {
            return Err(Error::Rejected);
        }
        Ok(identity)
    }
}
