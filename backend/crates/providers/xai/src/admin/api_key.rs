//! API Key 的导入、连接更新及导出合同

use chrono::Utc;
use gateway_admin::model::credential_file::{CREDENTIAL_SCHEMA_VERSION, FileAccount};
use gateway_admin::{
    model::{
        Revision,
        provider_credentials::{
            CredentialCommitGuard, PreparedCredentialCreate, PreparedCredentialRotation,
            PreparedCredentialRotationFacts, ProviderDocument,
        },
    },
    ports::provider::{ProviderAdminError, ProviderAdminErrorKind},
};
use gateway_core::account::{CredentialState, LoadedCredential, OutboundProxy, ProviderAccountId};
use gateway_core::routing::ProviderKind;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::error::{map_repository_error, provider_error};
use crate::credential::{ApiKeyCredential, XAI_AUTHENTICATION_KIND_API_KEY};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportDocument {
    authentication_kind: String,
    #[serde(default)]
    name: String,
    base_url: String,
    api_key: String,
    #[serde(default, rename = "modelAccess")]
    model_access: Option<gateway_core::account::AccountModelAccess>,
    #[serde(default, rename = "outboundProxyUrl")]
    outbound_proxy: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct KeyCredentials {
    schema_version: u32,
    api_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct KeyConnection {
    base_url: String,
}

pub(super) fn prepare_import(
    value: Value,
    default_proxy: Option<&OutboundProxy>,
) -> Result<PreparedCredentialCreate, ProviderAdminError> {
    let invalid = || provider_error(ProviderAdminErrorKind::Invalid);
    let input: ImportDocument = if value.get("authenticationKind").is_some() {
        let file = FileAccount::<KeyCredentials, KeyConnection>::deserialize(value)
            .map_err(|_| invalid())?;
        if file.credentials.schema_version != CREDENTIAL_SCHEMA_VERSION {
            return Err(invalid());
        }
        ImportDocument {
            authentication_kind: file.authentication_kind,
            name: file.label,
            base_url: file.connection.ok_or_else(invalid)?.base_url,
            api_key: file.credentials.api_key,
            model_access: file.model_access,
            outbound_proxy: file.outbound_proxy_url,
        }
    } else {
        serde_json::from_value(value).map_err(|_| invalid())?
    };
    if input.authentication_kind != XAI_AUTHENTICATION_KIND_API_KEY
        || input.name.len() > 512
        || input.name.chars().any(char::is_control)
    {
        return Err(provider_error(ProviderAdminErrorKind::Invalid));
    }
    let material =
        ApiKeyCredential::new(&input.base_url, input.api_key).map_err(map_repository_error)?;
    let outbound_proxy = input
        .outbound_proxy
        .as_deref()
        .map(OutboundProxy::parse)
        .transpose()
        .map_err(|_| provider_error(ProviderAdminErrorKind::Invalid))?
        .or_else(|| default_proxy.cloned());
    Ok(PreparedCredentialCreate {
        preserve_catalog_etag: None,
        account_id: ProviderAccountId::new(format!("acct_{}", Uuid::now_v7().simple()))
            .map_err(|_| provider_error(ProviderAdminErrorKind::Internal))?,
        provider_kind: ProviderKind::new("xai")
            .map_err(|_| provider_error(ProviderAdminErrorKind::Internal))?,
        name: if input.name.trim().is_empty() {
            "密钥账号".to_owned()
        } else {
            input.name
        },
        email: None,
        upstream_user_id: None,
        upstream_account_id: None,
        plan_type: None,
        authentication_kind: XAI_AUTHENTICATION_KIND_API_KEY.into(),
        provider_material: ProviderDocument::new(gateway_core::account::OpaqueProviderData::new(
            material.encode().into_inner(),
        )),
        has_refresh_token: false,
        access_token_expires_at: None,
        next_refresh_at: None,
        enabled: true,
        outbound_proxy,
        credential_state: CredentialState::Ready,
        credential_observed_at: Utc::now(),
        model_access: input.model_access,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateDocument {
    base_url: String,
    api_key: Option<String>,
}

struct CommitGuard;
impl CredentialCommitGuard for CommitGuard {
    fn finish(self: Box<Self>) {}
}

pub(super) fn prepare_rotation(
    current: LoadedCredential,
    document: ProviderDocument,
) -> Result<PreparedCredentialRotation, ProviderAdminError> {
    let old = ApiKeyCredential::decode(&current.credential).map_err(map_repository_error)?;
    let update: UpdateDocument =
        serde_json::from_value(Value::Object(document.into_provider_data().into_inner()))
            .map_err(|_| provider_error(ProviderAdminErrorKind::Invalid))?;
    let key_omitted = update.api_key.is_none();
    let material = ApiKeyCredential::new(
        &update.base_url,
        update
            .api_key
            .unwrap_or_else(|| old.api_key.expose().to_owned()),
    )
    .map_err(map_repository_error)?;
    let preserve_credential_state = key_omitted && old.base_url == material.base_url;
    Ok(PreparedCredentialRotation::new(
        PreparedCredentialRotationFacts {
            account_id: current.account.id().clone(),
            provider_kind: current.account.provider().clone(),
            expected_credential_revision: Revision::new(current.account.revision().get())
                .map_err(|_| provider_error(ProviderAdminErrorKind::Internal))?,
            replacement_identity: None,
            name: current.account.name().to_owned(),
            email: None,
            plan_type: None,
            preserve_profile: true,
            preserve_catalog_etag: None,
            preserve_credential_state,
            preserve_access_token_expiry: false,
            provider_material: ProviderDocument::new(
                gateway_core::account::OpaqueProviderData::new(material.encode().into_inner()),
            ),
            has_refresh_token: false,
            access_token_expires_at: None,
            next_refresh_at: None,
        },
        Box::new(CommitGuard),
    ))
}
