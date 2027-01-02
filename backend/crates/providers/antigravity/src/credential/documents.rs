//! CPR 原生账号文件包含可续期凭据与已存观测，导入重新验证身份与权限

use super::{
    CredentialService, Material,
    api_key::{API_KEY, ApiKeyDocument, ApiKeyMaterial},
    oauth::{error, valid_token},
};
use chrono::{DateTime, Utc};
use gateway_admin::model::credential_file::{CREDENTIAL_SCHEMA_VERSION, FileAccount};
use gateway_admin::model::problem::ProviderError;
use gateway_admin::{
    model::provider_credentials::{
        PrepareCredentialImport, PrepareCredentialRotation, PreparedCredentialImport,
        PreparedCredentialRotation, ProviderDocument, ProviderExport,
        ProviderExportCredentialInput,
    },
    ports::provider::{ProviderAdminError, ProviderAdminErrorKind as Kind},
};
use gateway_core::account::{OpaqueProviderData, ProviderAccountId};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountFile {
    accounts: Vec<FileAccount<Credentials, Connection>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Connection {
    base_url: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Credentials {
    ApiKey(KeyCredentials),
    OAuth(OAuthCredentials),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct KeyCredentials {
    schema_version: u32,
    api_key: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OAuthCredentials {
    schema_version: u32,
    refresh_token: String,
    // 历史观测只校验形态，刷新后重新取得身份、权限和有效期
    #[serde(rename = "registration")]
    _registration: Option<String>,
    #[serde(rename = "subject")]
    _subject: Option<String>,
    #[serde(rename = "accessToken")]
    _access_token: Option<String>,
    #[serde(rename = "accessTokenExpiresAt")]
    _expires: Option<DateTime<Utc>>,
    #[serde(rename = "nextRefreshAt")]
    _next: Option<DateTime<Utc>>,
    #[serde(rename = "scopes")]
    _scopes: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Rotation {
    refresh_token: String,
}

enum Entry {
    ApiKey(ApiKeyDocument),
    OAuth(String, String),
}

impl CredentialService {
    pub(crate) async fn prepare_import(
        &self,
        input: PrepareCredentialImport,
    ) -> Result<PreparedCredentialImport, ProviderAdminError> {
        let document = Value::Object(input.document.into_provider_data().into_inner());
        if document.get("authentication_kind").and_then(Value::as_str) == Some(API_KEY) {
            let entry = serde_json::from_value(document).map_err(|_| error(Kind::Invalid))?;
            return Ok(PreparedCredentialImport {
                provider_kind: self.kind.clone(),
                credentials: vec![self.prepare_api_key(entry, input.default_outbound_proxy)?],
            });
        }
        let file: AccountFile =
            serde_json::from_value(document).map_err(|_| error(Kind::Invalid))?;
        if file.accounts.is_empty() || file.accounts.len() > 200 {
            return Err(error(Kind::Invalid));
        }
        let mut tokens = HashSet::new();
        let mut entries = Vec::with_capacity(file.accounts.len());
        // 全部本地格式检查先于任何可能轮换 RT 的上游请求
        for item in file.accounts {
            let proxy = item
                .outbound_proxy_url
                .as_deref()
                .map(gateway_core::account::OutboundProxy::parse)
                .transpose()
                .map_err(|_| error(Kind::Invalid))?
                .or_else(|| input.default_outbound_proxy.clone());
            let entry = match (
                item.authentication_kind.as_str(),
                item.credentials,
                item.connection,
            ) {
                (API_KEY, Credentials::ApiKey(key), Some(connection))
                    if key.schema_version == CREDENTIAL_SCHEMA_VERSION =>
                {
                    let entry = ApiKeyDocument {
                        authentication_kind: item.authentication_kind,
                        name: item.label,
                        base_url: connection.base_url,
                        api_key: key.api_key,
                    };
                    entry.validate()?;
                    Entry::ApiKey(entry)
                }
                ("oauth", Credentials::OAuth(data), None)
                    if data.schema_version == CREDENTIAL_SCHEMA_VERSION
                        && !item.label.chars().any(char::is_control)
                        && valid_token(&data.refresh_token)
                        && tokens.insert(data.refresh_token.clone()) =>
                {
                    Entry::OAuth(item.label, data.refresh_token)
                }
                _ => return Err(error(Kind::Invalid)),
            };
            entries.push((entry, proxy, item.model_access));
        }
        let mut credentials = Vec::with_capacity(entries.len());
        let mut subjects = HashSet::new();
        let profile = if tokens.is_empty() {
            None
        } else {
            Some(self.request_profile().await?)
        };
        for (entry, proxy, policy) in entries {
            let mut prepared = match entry {
                Entry::ApiKey(key) => self.prepare_api_key(key, proxy)?,
                Entry::OAuth(label, token) => {
                    let grant = self
                        .oauth
                        .verify_import(
                            &token,
                            proxy.as_ref(),
                            profile.as_ref().ok_or_else(|| error(Kind::Internal))?,
                            None,
                        )
                        .await?;
                    if !subjects.insert(grant.material.subject.clone()) {
                        return Err(ProviderError::DuplicateGoogleAccount.into());
                    }
                    self.prepare_create(label, grant, proxy)?
                }
            };
            prepared.model_access = policy;
            credentials.push(prepared);
        }
        Ok(PreparedCredentialImport {
            provider_kind: self.kind.clone(),
            credentials,
        })
    }

    pub(crate) async fn prepare_rotation(
        &self,
        input: PrepareCredentialRotation,
    ) -> Result<PreparedCredentialRotation, ProviderAdminError> {
        if input.account.provider_kind != self.kind {
            return Err(error(Kind::Invalid));
        }
        let account_id =
            ProviderAccountId::new(input.account.id).map_err(|_| error(Kind::Invalid))?;
        let current = self.current(&account_id).await?;
        if current.account.revision().get() != input.account.credential_revision.get()
            || current.account.authentication_kind() != input.account.authentication_kind
        {
            return Err(error(Kind::Conflict));
        }
        if current.account.authentication_kind() == API_KEY {
            return self.rotate_api_key(&current, input.provider_material);
        }
        let entry: Rotation = serde_json::from_value(Value::Object(
            input.provider_material.into_provider_data().into_inner(),
        ))
        .map_err(|_| error(Kind::Invalid))?;
        let guards = self.lock_rotation(&current.account).await?;
        let profile = self.request_profile().await?;
        let grant = self
            .oauth
            .verify_import(
                &entry.refresh_token,
                current.account.outbound_proxy(),
                &profile,
                Some(&self.egress(current.account.id())),
            )
            .await?;
        // 同一 subject 的更新保持本地名称；另一账号只能作为新账号导入
        self.rotation(&current.account, grant, guards)
    }

    pub(crate) fn export_credentials(
        &self,
        credentials: Vec<ProviderExportCredentialInput>,
    ) -> Result<ProviderExport, ProviderAdminError> {
        let mut account_ids = Vec::with_capacity(credentials.len());
        let mut accounts = Vec::with_capacity(credentials.len());
        for input in credentials {
            if input.account.provider_kind != self.kind {
                return Err(error(Kind::Invalid));
            }
            let account = input.account;
            let (credentials, connection) = match account.authentication_kind.as_str() {
                API_KEY => {
                    let material = ApiKeyMaterial::from_document(input.provider_material)?;
                    (
                        json!({"schemaVersion":CREDENTIAL_SCHEMA_VERSION,"apiKey":material.api_key}),
                        Some(json!({"baseUrl":material.base_url})),
                    )
                }
                "oauth" => {
                    let material: Material = serde_json::from_value(Value::Object(
                        input.provider_material.into_provider_data().into_inner(),
                    ))
                    .map_err(|_| error(Kind::Invalid))?;
                    if material.registration != self.oauth.registration()
                        || account.upstream_user_id.as_deref() != Some(material.subject.as_str())
                        || !valid_token(&material.refresh_token)
                    {
                        return Err(error(Kind::Invalid));
                    }
                    (
                        json!({
                            "schemaVersion": material.schema_version,
                            "registration": material.registration,
                            "subject": material.subject,
                            "scopes": material.scopes,
                            "accessToken": material.access_token,
                            "refreshToken": material.refresh_token,
                            "accessTokenExpiresAt": account.access_token_expires_at,
                            "nextRefreshAt": account.next_refresh_at,
                        }),
                        None,
                    )
                }
                _ => return Err(error(Kind::Invalid)),
            };
            account_ids.push(ProviderAccountId::new(account.id).map_err(|_| error(Kind::Invalid))?);
            accounts.push(FileAccount {
                authentication_kind: account.authentication_kind,
                label: account.name,
                email: account.email,
                user_id: account.upstream_user_id,
                account_id: account.upstream_account_id,
                plan_type: account.plan_type,
                credentials,
                connection,
                model_access: Some(account.model_access),
                outbound_proxy_url: account
                    .outbound_proxy
                    .map(|proxy| proxy.expose_url().to_owned()),
            });
        }
        let document = serde_json::Map::from_iter([("accounts".into(), json!(accounts))]);
        Ok(ProviderExport {
            provider_kind: self.kind.clone(),
            account_ids,
            document: ProviderDocument::new(OpaqueProviderData::new(document)),
        })
    }
}
