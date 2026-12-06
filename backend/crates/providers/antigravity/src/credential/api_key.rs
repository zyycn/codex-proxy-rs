//! GenAI API Key 凭据、连接更新与可重导入的账号文档

use super::{CredentialService, oauth::error};
use chrono::Utc;
use gateway_admin::{
    model::{
        Revision,
        provider_credentials::{
            CredentialCommitGuard, PreparedCredentialCreate, PreparedCredentialRotation,
            PreparedCredentialRotationFacts, ProviderDocument,
        },
    },
    ports::provider::{ProviderAdminError, ProviderAdminErrorKind as Kind},
};
use gateway_core::account::{
    CredentialState, LoadedCredential, OpaqueProviderData, OutboundProxy, ProviderAccountId,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

pub(crate) const API_KEY: &str = "api_key";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApiKeyMaterial {
    schema_version: u32,
    pub(crate) base_url: Url,
    pub(crate) api_key: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ApiKeyDocument {
    authentication_kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    name: String,
    base_url: String,
    api_key: String,
    #[serde(default, rename = "createdAt", skip_serializing_if = "Option::is_none")]
    created_at: Option<chrono::DateTime<Utc>>,
    #[serde(default, rename = "updatedAt", skip_serializing_if = "Option::is_none")]
    updated_at: Option<chrono::DateTime<Utc>>,
}

impl ApiKeyMaterial {
    fn validate(&self) -> Result<(), ProviderAdminError> {
        if self.schema_version != 1
            || !matches!(self.base_url.scheme(), "http" | "https")
            || self.base_url.host_str().is_none()
            || !self.base_url.username().is_empty()
            || self.base_url.password().is_some()
            || self.base_url.query().is_some()
            || self.base_url.fragment().is_some()
            || self.base_url.as_str().len() > 2048
            || self.api_key.is_empty()
            || self.api_key.len() > 16 * 1024
            || !self.api_key.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(error(Kind::Invalid).with_public_message("API Key 或上游地址无效"));
        }
        Ok(())
    }

    pub(crate) fn load(current: &LoadedCredential) -> Result<Self, ProviderAdminError> {
        if current.account.authentication_kind() != API_KEY {
            return Err(error(Kind::Unsupported));
        }
        let material: Self = serde_json::from_value(Value::Object(
            current.credential.expose_to_provider().clone(),
        ))
        .map_err(|_| error(Kind::Invalid))?;
        material.validate()?;
        Ok(material)
    }

    pub(crate) fn configuration(&self) -> ProviderDocument {
        ProviderDocument::new(OpaqueProviderData::new(serde_json::Map::from_iter([(
            "base_url".into(),
            json!(self.base_url),
        )])))
    }

    pub(super) fn from_document(document: ProviderDocument) -> Result<Self, ProviderAdminError> {
        let material: Self =
            serde_json::from_value(Value::Object(document.into_provider_data().into_inner()))
                .map_err(|_| error(Kind::Invalid))?;
        material.validate()?;
        Ok(material)
    }

    fn document(self) -> Result<ProviderDocument, ProviderAdminError> {
        let Value::Object(value) = serde_json::to_value(self).map_err(|_| error(Kind::Internal))?
        else {
            return Err(error(Kind::Internal));
        };
        Ok(ProviderDocument::new(OpaqueProviderData::new(value)))
    }

    pub(super) fn export(
        self,
        account: gateway_admin::model::accounts::AccountRecord,
    ) -> ApiKeyDocument {
        ApiKeyDocument {
            authentication_kind: API_KEY.into(),
            name: account.name,
            base_url: self.base_url.into(),
            api_key: self.api_key,
            created_at: Some(account.created_at),
            updated_at: Some(account.updated_at),
        }
    }
}

impl ApiKeyDocument {
    pub(super) fn validate(&self) -> Result<(), ProviderAdminError> {
        if self.authentication_kind != API_KEY
            || self.name.chars().any(char::is_control)
            || self.base_url.chars().any(char::is_control)
        {
            return Err(error(Kind::Invalid));
        }
        ApiKeyMaterial {
            schema_version: 1,
            base_url: Url::parse(&self.base_url).map_err(|_| error(Kind::Invalid))?,
            api_key: self.api_key.clone(),
        }
        .validate()
    }
}

struct CommitGuard;
impl CredentialCommitGuard for CommitGuard {
    fn finish(self: Box<Self>) {}
}

impl CredentialService {
    pub(super) fn prepare_api_key(
        &self,
        input: ApiKeyDocument,
        outbound_proxy: Option<OutboundProxy>,
    ) -> Result<PreparedCredentialCreate, ProviderAdminError> {
        input.validate()?;
        let material = ApiKeyMaterial {
            schema_version: 1,
            base_url: Url::parse(&input.base_url).map_err(|_| error(Kind::Invalid))?,
            api_key: input.api_key,
        };
        Ok(PreparedCredentialCreate {
            preserve_catalog_etag: None,
            account_id: ProviderAccountId::new(format!("acct_{}", uuid::Uuid::now_v7().simple()))
                .map_err(|_| error(Kind::Internal))?,
            provider_kind: self.kind.clone(),
            name: if input.name.trim().is_empty() {
                "密钥账号".into()
            } else {
                input.name
            },
            email: None,
            upstream_user_id: None,
            upstream_account_id: None,
            plan_type: None,
            authentication_kind: API_KEY.into(),
            provider_material: material.document()?,
            has_refresh_token: false,
            access_token_expires_at: None,
            next_refresh_at: None,
            enabled: true,
            credential_state: CredentialState::Ready,
            credential_observed_at: Utc::now(),
            model_access: None,
            outbound_proxy,
        })
    }

    pub(super) fn rotate_api_key(
        &self,
        current: &LoadedCredential,
        document: ProviderDocument,
    ) -> Result<PreparedCredentialRotation, ProviderAdminError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Update {
            base_url: String,
            api_key: Option<String>,
        }
        let update: Update =
            serde_json::from_value(Value::Object(document.into_provider_data().into_inner()))
                .map_err(|_| error(Kind::Invalid))?;
        if update.base_url.chars().any(char::is_control) {
            return Err(error(Kind::Invalid));
        }
        let mut material = ApiKeyMaterial::load(current)?;
        material.base_url = Url::parse(&update.base_url).map_err(|_| error(Kind::Invalid))?;
        if let Some(key) = update.api_key {
            material.api_key = key;
        }
        material.validate()?;
        Ok(PreparedCredentialRotation::new(
            PreparedCredentialRotationFacts {
                account_id: current.account.id().clone(),
                provider_kind: self.kind.clone(),
                expected_credential_revision: Revision::new(current.account.revision().get())
                    .map_err(|_| error(Kind::Internal))?,
                replacement_identity: None,
                name: current.account.name().into(),
                email: None,
                plan_type: None,
                preserve_profile: false,
                preserve_catalog_etag: None,
                preserve_credential_state: false,
                preserve_access_token_expiry: false,
                provider_material: material.document()?,
                has_refresh_token: false,
                access_token_expires_at: None,
                next_refresh_at: None,
            },
            Box::new(CommitGuard),
        ))
    }
}
