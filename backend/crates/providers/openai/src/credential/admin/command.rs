//! 用已核实的身份与凭据准备 OpenAI 账号创建、重授权和轮换命令

use std::time::SystemTime;

use chrono::{DateTime, Utc};
use gateway_core::account::{
    AccountErrorReason, CredentialCasUpdate, CredentialRevision, CredentialState, LoadedCredential,
    NewProviderAccount, ProviderAccount, ProviderAccountId, ProviderAccountIdentity,
    ProviderAccountUpdate, QuotaState,
};
use gateway_core::routing::ProviderKind;
use secrecy::ExposeSecret;
use serde_json::Value;

use super::{
    CodexCredentialAdmin, CodexCredentialAdminError, ImportCodexOAuthCredential,
    OAuthAuthorization, PROVIDER_NAME, PreparedCodexCredentialRotation,
    UnresolvedCodexOAuthCredential,
};
use crate::credential::ResponsesTransport;
use crate::credential::api_key::{
    ApiKeyCredentialData, ApiKeyProtocol, CODEX_AUTHENTICATION_KIND_API_KEY,
};
use crate::credential::codec::CodexCredentialCodec;
use crate::credential::types::{
    CODEX_AUTHENTICATION_KIND_OAUTH, CodexCredentialData, CodexOAuthMetadata, CodexOAuthSecret,
};

impl CodexCredentialAdmin {
    pub(super) fn prepare_api_key(
        &self,
        account_id: String,
        name: String,
        data: ApiKeyCredentialData,
    ) -> Result<NewProviderAccount, CodexCredentialAdminError> {
        if name.trim().is_empty() {
            return Err(CodexCredentialAdminError::InvalidInput);
        }
        let credential = CodexCredentialCodec::encode_complete(CodexCredentialData::ApiKey(data))
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let account = ProviderAccount::new(
            ProviderAccountId::new(account_id)
                .map_err(|_| CodexCredentialAdminError::InvalidInput)?,
            ProviderKind::new(PROVIDER_NAME)
                .map_err(|_| CodexCredentialAdminError::InvalidInput)?,
            name,
            None,
            CODEX_AUTHENTICATION_KIND_API_KEY.to_owned(),
            CredentialRevision::new(1).map_err(|_| CodexCredentialAdminError::InvalidCredential)?,
            None,
        )
        .with_account_facts(
            true,
            CredentialState::Ready,
            QuotaState::unknown(),
            None,
            None,
        );
        Ok(NewProviderAccount {
            account,
            credential,
            model_access: None,
        })
    }

    pub(crate) fn prepare_api_key_rotation(
        &self,
        current: LoadedCredential,
        material: Value,
    ) -> Result<PreparedCodexCredentialRotation, CodexCredentialAdminError> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Rotation {
            base_url: String,
            protocol: Option<ApiKeyProtocol>,
            transport: ResponsesTransport,
            api_key: Option<String>,
        }
        let rotation: Rotation = serde_json::from_value(material)
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?;
        let CodexCredentialData::ApiKey(mut data) =
            CodexCredentialCodec::decode_complete(&current.credential)
                .map_err(|_| CodexCredentialAdminError::InvalidCredential)?
        else {
            return Err(CodexCredentialAdminError::InvalidCredential);
        };
        data.base_url = rotation.base_url;
        if let Some(protocol) = rotation.protocol {
            data.protocol = protocol;
        }
        data.transport = rotation.transport;
        if let Some(api_key) = rotation.api_key {
            data.api_key = api_key;
        }
        let credential = CodexCredentialCodec::encode_complete(CodexCredentialData::ApiKey(data))
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let profile = ProviderAccountUpdate {
            account_id: current.account.id().clone(),
            name: current.account.name().to_owned(),
            email: None,
            plan_type: None,
        };
        let credential = CredentialCasUpdate::new(
            current.account.id().clone(),
            current.account.revision(),
            profile.clone(),
            credential,
            false,
            None,
            None,
        )
        .map_err(|_| CodexCredentialAdminError::InvalidCredential)?
        .with_account_state(CredentialState::Ready, SystemTime::now(), None, None);
        Ok(PreparedCodexCredentialRotation {
            profile,
            credential,
            replacement_identity: None,
            refresh_guards: None,
        })
    }

    pub(crate) fn prepare_transport_update(
        &self,
        current: LoadedCredential,
        material: Value,
    ) -> Result<PreparedCodexCredentialRotation, CodexCredentialAdminError> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Connection {
            transport: ResponsesTransport,
        }
        let connection: Connection = serde_json::from_value(material)
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?;
        let mut data = CodexCredentialCodec::decode_complete(&current.credential)
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        data.oauth_mut()
            .ok_or(CodexCredentialAdminError::InvalidCredential)?
            .transport = connection.transport;
        let credential = CodexCredentialCodec::encode_complete(data)
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let profile = ProviderAccountUpdate {
            account_id: current.account.id().clone(),
            name: current.account.name().to_owned(),
            email: current.account.email().map(str::to_owned),
            plan_type: current.account.plan_type().map(str::to_owned),
        };
        let credential = CredentialCasUpdate::new(
            current.account.id().clone(),
            current.account.revision(),
            profile.clone(),
            credential,
            current.account.has_refresh_token(),
            current.account.access_token_expires_at(),
            current.account.next_refresh_at(),
        )
        .map_err(|_| CodexCredentialAdminError::InvalidCredential)?
        .preserving_profile()
        .preserving_access_token_expiry();
        Ok(PreparedCodexCredentialRotation {
            profile,
            credential,
            replacement_identity: None,
            refresh_guards: None,
        })
    }

    pub fn prepare_import(
        &self,
        input: ImportCodexOAuthCredential,
    ) -> Result<NewProviderAccount, CodexCredentialAdminError> {
        let account_id = ProviderAccountId::new(input.account_id)
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?;
        let provider = ProviderKind::new(PROVIDER_NAME)
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?;
        if input.name.trim().is_empty() {
            return Err(CodexCredentialAdminError::InvalidInput);
        }
        let access_token_expires_at = optional_time(input.verified_account.access_token_expires_at);
        let revision =
            CredentialRevision::new(1).map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let upstream_user_id = input.verified_account.chatgpt_user_id.clone();
        let credential =
            CodexCredentialCodec::encode_new(&input.secret, &input.verified_account, Vec::new())
                .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let account = ProviderAccount::new(
            account_id,
            provider,
            input.name,
            Some(upstream_user_id),
            CODEX_AUTHENTICATION_KIND_OAUTH.to_owned(),
            revision,
            access_token_expires_at,
        )
        .with_profile(
            input.verified_account.email,
            Some(input.verified_account.chatgpt_account_id),
            input.verified_account.plan_type,
        )
        .with_account_facts(
            input.enabled,
            CredentialState::Ready,
            QuotaState::unknown(),
            None,
            None,
        )
        .with_refresh_schedule(
            input.secret.refresh_token.is_some(),
            optional_time(input.next_refresh_at),
        );
        Ok(NewProviderAccount {
            model_access: Default::default(),
            account,
            credential,
        })
    }

    /// 为已取得 OAuth access token、但资料尚未补全的账号创建最小记录
    ///
    /// 接受调用方已取得的身份投影；本方法不发起 usage/profile 请求
    pub(crate) fn prepare_unresolved_oauth(
        &self,
        input: UnresolvedCodexOAuthCredential,
    ) -> Result<NewProviderAccount, CodexCredentialAdminError> {
        let account_id = ProviderAccountId::new(input.account_id)
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?;
        let provider = ProviderKind::new(PROVIDER_NAME)
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?;
        let revision =
            CredentialRevision::new(1).map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let CodexOAuthMetadata {
            email,
            chatgpt_plan_type: plan_type,
            chatgpt_user_id: upstream_user_id,
            chatgpt_account_id: upstream_account_id,
        } = input.metadata;
        let has_upstream_user_id = upstream_user_id.is_some();
        let credential = CodexCredentialCodec::encode_unresolved(&input.secret, input.registration)
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let account = ProviderAccount::new(
            account_id,
            provider,
            input.name,
            upstream_user_id,
            CODEX_AUTHENTICATION_KIND_OAUTH.to_owned(),
            revision,
            optional_time(input.access_token_expires_at),
        )
        .with_profile(email, upstream_account_id, plan_type)
        .with_account_facts(
            input.enabled,
            if has_upstream_user_id {
                CredentialState::Ready
            } else {
                CredentialState::Unknown
            },
            QuotaState::unknown(),
            (!has_upstream_user_id).then_some(AccountErrorReason::AccountUnverified),
            None,
        )
        .with_refresh_schedule(
            input.secret.refresh_token.is_some(),
            optional_time(input.next_refresh_at),
        );
        Ok(NewProviderAccount {
            model_access: Default::default(),
            account,
            credential,
        })
    }

    /// 重新授权提供本次登录的身份；普通令牌续期只轮换凭据
    pub(crate) fn prepare_oauth_rotation(
        &self,
        current: LoadedCredential,
        secret: CodexOAuthSecret,
        authorization: Option<OAuthAuthorization>,
        access_token_expires_at: Option<DateTime<Utc>>,
        next_refresh_at: Option<DateTime<Utc>>,
    ) -> Result<PreparedCodexCredentialRotation, CodexCredentialAdminError> {
        if current.account.provider().as_str() != PROVIDER_NAME
            || current.account.authentication_kind() != CODEX_AUTHENTICATION_KIND_OAUTH
        {
            return Err(CodexCredentialAdminError::InvalidCredential);
        }
        let mut data = CodexCredentialCodec::decode_complete(&current.credential)
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let oauth = data
            .oauth_mut()
            .ok_or(CodexCredentialAdminError::InvalidCredential)?;
        let mut profile = ProviderAccountUpdate {
            account_id: current.account.id().clone(),
            name: current.account.name().to_owned(),
            email: current.account.email().map(str::to_owned),
            plan_type: current.account.plan_type().map(str::to_owned),
        };
        let reauthorization = authorization.is_some();
        let mut replacement_identity = None;
        if let Some(authorization) = authorization {
            oauth.client_id = Some(authorization.client_id);
            oauth.scopes = authorization.scopes;
            let metadata = authorization.metadata;
            let user_id = metadata
                .chatgpt_user_id
                .filter(|id| !id.trim().is_empty())
                .ok_or(CodexCredentialAdminError::InvalidCredential)?;
            if current.account.upstream_user_id() != Some(user_id.as_str())
                || current.account.upstream_account_id() != metadata.chatgpt_account_id.as_deref()
            {
                replacement_identity = Some(ProviderAccountIdentity::new(
                    user_id,
                    metadata.chatgpt_account_id,
                ));
                oauth.cookies.clear();
                oauth.principal = None;
            }
            profile.email = metadata.email;
            profile.plan_type = metadata.chatgpt_plan_type;
        }
        let same_access_token = oauth.access_token == *secret.access_token.expose_secret();
        oauth.access_token = secret.access_token.expose_secret().to_owned();
        oauth.refresh_token = secret
            .refresh_token
            .as_ref()
            .map(|value| value.expose_secret().to_owned());
        oauth.id_token = secret
            .id_token
            .as_ref()
            .map(|value| value.expose_secret().to_owned());
        let credential = CodexCredentialCodec::encode_complete(data)
            .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let credential = CredentialCasUpdate::new(
            current.account.id().clone(),
            current.account.revision(),
            profile.clone(),
            credential,
            secret.refresh_token.is_some(),
            optional_time(access_token_expires_at),
            optional_time(next_refresh_at),
        )
        .map_err(|_| CodexCredentialAdminError::InvalidCredential)?;
        let credential = if same_access_token {
            credential.preserving_access_token_expiry()
        } else {
            credential
        };
        Ok(PreparedCodexCredentialRotation {
            profile,
            credential: if reauthorization {
                credential
            } else {
                credential.preserving_profile()
            },
            replacement_identity,
            refresh_guards: None,
        })
    }
}

fn optional_time(value: Option<chrono::DateTime<chrono::Utc>>) -> Option<SystemTime> {
    value.map(SystemTime::from)
}
