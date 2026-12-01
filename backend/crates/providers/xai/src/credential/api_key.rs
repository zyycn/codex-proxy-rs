//! API Key 凭据校验与无敏感字段的连接配置投影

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
        if wire.schema_version != 1 {
            return Err(GrokCredentialRepositoryError::InvalidCredentialData(None));
        }
        Self::new(&wire.base_url, std::mem::take(&mut wire.api_key))
    }

    pub(crate) fn encode(&self) -> PlaintextCredential {
        let mut object = self.configuration().into_inner();
        object.insert("schema_version".into(), json!(1));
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
) -> Result<Value, crate::credential::GrokCredentialRepositoryError> {
    let material = ApiKeyCredential::decode(&current.credential)?;
    let mut value = json!({"authentication_kind": XAI_AUTHENTICATION_KIND_API_KEY,
        "name": current.account.name(), "base_url": material.base_url.as_str().trim_end_matches('/'),
        "api_key": material.api_key.expose(), "modelAccess": current.account.model_access()});
    if let Some(proxy) = current.account.outbound_proxy() {
        value["outboundProxyUrl"] = json!(proxy.expose_url());
    }
    Ok(value)
}
