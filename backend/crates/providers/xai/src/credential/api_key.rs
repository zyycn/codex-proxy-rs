//! API Key 凭据校验与无敏感字段的连接配置投影

use gateway_admin::model::credential_file::{CREDENTIAL_SCHEMA_VERSION, FileAccount};
use gateway_core::account::{OpaqueProviderData, PlaintextCredential};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

use super::GrokCredentialRepositoryError;
use crate::SecretValue;

pub const XAI_AUTHENTICATION_KIND_API_KEY: &str = "api_key";

#[derive(Deserialize, Serialize, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
struct ApiKeyWire {
    schema_version: u32,
    base_url: String,
    api_key: String,
}

pub(crate) struct ApiKeyCredential {
    pub(crate) base_url: Url,
    pub(crate) api_key: SecretValue,
}

impl ApiKeyCredential {
    pub(crate) fn new(
        base_url: &str,
        api_key: String,
    ) -> Result<Self, GrokCredentialRepositoryError> {
        let base_url = crate::transport::config::api_base_url(base_url)
            .ok_or(GrokCredentialRepositoryError::InvalidInput("base_url"))?;
        if api_key.is_empty()
            || api_key.len() > 16 * 1024
            || !api_key.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(GrokCredentialRepositoryError::InvalidInput("api_key"));
        }
        Ok(Self {
            base_url,
            api_key: SecretValue::new(api_key),
        })
    }

    pub(crate) fn decode(
        value: &PlaintextCredential,
    ) -> Result<Self, GrokCredentialRepositoryError> {
        let mut wire: ApiKeyWire =
            serde_json::from_value(Value::Object(value.expose_to_provider().clone()))
                .map_err(|_| GrokCredentialRepositoryError::InvalidCredentialData(None))?;
        if wire.schema_version != CREDENTIAL_SCHEMA_VERSION {
            return Err(GrokCredentialRepositoryError::InvalidCredentialData(None));
        }
        Self::new(&wire.base_url, std::mem::take(&mut wire.api_key))
    }

    pub(crate) fn encode(&self) -> PlaintextCredential {
        let mut object = self.configuration().into_inner();
        object.insert("schema_version".into(), json!(CREDENTIAL_SCHEMA_VERSION));
        object.insert("api_key".into(), json!(self.api_key.expose()));
        PlaintextCredential::new(object)
    }

    pub(crate) fn configuration(&self) -> OpaqueProviderData {
        OpaqueProviderData::new(serde_json::Map::from_iter([(
            "base_url".into(),
            json!(self.base_url.as_str().trim_end_matches('/')),
        )]))
    }
}

pub(crate) fn export(
    current: &gateway_core::account::LoadedCredential,
) -> Result<FileAccount, crate::credential::GrokCredentialRepositoryError> {
    let material = ApiKeyCredential::decode(&current.credential)?;
    Ok(FileAccount::new(
        &current.account,
        json!({"schemaVersion":CREDENTIAL_SCHEMA_VERSION,"apiKey":material.api_key.expose()}),
        Some(json!({"baseUrl":material.base_url.as_str().trim_end_matches('/')})),
    ))
}
