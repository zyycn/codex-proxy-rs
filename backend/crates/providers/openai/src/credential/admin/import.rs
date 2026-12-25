//! OpenAI 导入凭据的令牌补全、身份验证与账号组装

use chrono::{DateTime, Utc};
use gateway_core::account::{NewProviderAccount, ProviderAccountId};
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use uuid::Uuid;

use super::document::{
    ParsedCodexAuthentication, ParsedOAuthAuthentication, parse_import_document,
};
use super::{
    CodexCredentialAdmin, CodexCredentialAdminError, CodexCredentialAdminService,
    PreparedCodexAccountImport, UnresolvedCodexOAuthCredential, map_refresh_failure,
};
use crate::credential::codec::OAuthRegistration;
use crate::credential::recovery_log::CodexOAuthRecoveryOperation;
use crate::credential::token_client::{PersonalAccessTokenError, RefreshReason};
use crate::credential::types::{
    CodexOAuthSecret, parse_access_token_expiration, parse_chatgpt_jwt_claims,
};

impl CodexCredentialAdminService {
    /// 归一导入 OAuth 凭据到唯一 `NewProviderAccount` 写入路径
    ///
    /// OAuth 导入先取得 access token（直接提供或 RT exchange），再按官方
    /// `parse_chatgpt_jwt_claims` 从 ID token/access token 本地投影账号资料
    /// at- PAT 使用 whoami 取得身份，并丢弃不适用的 RT、ID token 和刷新计划
    pub async fn prepare_import_document_with_proxy(
        &self,
        payload: Value,
        default_proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<PreparedCodexAccountImport, CodexCredentialAdminError> {
        let candidates = parse_import_document(&payload, default_proxy)?;
        let mut accounts = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            let mut prepared = match candidate.authentication {
                ParsedCodexAuthentication::ApiKey(data) => CodexCredentialAdmin.prepare_api_key(
                    format!("acct_{}", Uuid::now_v7().simple()),
                    candidate.name.unwrap_or_else(|| "密钥账号".to_owned()),
                    data,
                )?,
                ParsedCodexAuthentication::OAuth(authentication) => {
                    self.prepare_oauth_import(
                        authentication,
                        candidate.name.or(candidate.email),
                        candidate.outbound_proxy.as_ref(),
                    )
                    .await?
                }
            };
            prepared.model_access = candidate.model_access;
            prepared.account = prepared
                .account
                .with_outbound_proxy(candidate.outbound_proxy);
            accounts.push(prepared);
        }
        Ok(PreparedCodexAccountImport { accounts })
    }

    async fn prepare_oauth_import(
        &self,
        authentication: ParsedOAuthAuthentication,
        name: Option<String>,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<NewProviderAccount, CodexCredentialAdminError> {
        let account_id = format!("acct_{}", Uuid::now_v7().simple());
        let typed_account_id = ProviderAccountId::new(account_id.clone())
            .map_err(|_| CodexCredentialAdminError::InvalidInput)?;
        let (mut secret, mut access_token_expires_at) = self
            .resolve_import_tokens(
                &typed_account_id,
                authentication.access_token,
                authentication.refresh_token,
                authentication.id_token,
                proxy,
            )
            .await?;
        let metadata = if secret
            .access_token
            .expose_secret()
            .trim()
            .starts_with("at-")
        {
            let token = secret.access_token.expose_secret().trim();
            let metadata = self
                .personal_access_token_client
                .as_ref()
                .ok_or(PersonalAccessTokenError::Unavailable)?
                .personal_access_token_metadata(token, proxy)
                .await?;
            secret = CodexOAuthSecret {
                access_token: SecretString::from(token),
                refresh_token: None,
                id_token: None,
            };
            access_token_expires_at = None;
            metadata
        } else {
            // 普通 OAuth 仍按 ID token、access token 的顺序投影，不调用 whoami
            let id_metadata = secret
                .id_token
                .as_ref()
                .and_then(|token| parse_chatgpt_jwt_claims(token.expose_secret()).ok())
                .unwrap_or_default();
            id_metadata.with_access_token_fallback(&secret.access_token)
        };
        let can_refresh = secret.refresh_token.is_some();
        if !secret.access_token.expose_secret().starts_with("at-") {
            access_token_expires_at =
                access_token_expires_at.or(authentication.access_token_expires_at);
            if !can_refresh && access_token_expires_at.is_some_and(|at| at <= Utc::now()) {
                return Err(CodexCredentialAdminError::InvalidCredential);
            }
        }
        CodexCredentialAdmin.prepare_unresolved_oauth(UnresolvedCodexOAuthCredential {
            account_id,
            name: name
                .or_else(|| metadata.email.clone())
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "Codex OAuth".to_owned()),
            registration: authentication
                .registration
                .unwrap_or_else(|| OAuthRegistration::new(Uuid::new_v4().to_string())),
            secret,
            metadata,
            access_token_expires_at,
            next_refresh_at: authentication.next_refresh_at.filter(|_| can_refresh),
            enabled: true,
        })
    }

    async fn resolve_import_tokens(
        &self,
        account_id: &ProviderAccountId,
        access_token: Option<String>,
        refresh_token: Option<String>,
        id_token: Option<String>,
        proxy: Option<&gateway_core::account::OutboundProxy>,
    ) -> Result<(CodexOAuthSecret, Option<DateTime<Utc>>), CodexCredentialAdminError> {
        let id_token = id_token.map(SecretString::from);
        if let Some(access_token) = access_token {
            let access_token_expires_at = parse_access_token_expiration(&access_token);
            // 已知过期且无法刷新的 AT 不能产生可用账号
            if refresh_token.is_none()
                && access_token_expires_at
                    .as_ref()
                    .is_some_and(|expires_at| expires_at <= &Utc::now())
            {
                return Err(CodexCredentialAdminError::InvalidCredential);
            }
            let secret = CodexOAuthSecret {
                access_token: SecretString::from(access_token),
                refresh_token: refresh_token.map(SecretString::from),
                id_token,
            };
            Self::record_recovery_log(
                CodexOAuthRecoveryOperation::ImportDirect,
                Some(account_id.as_str()),
                &secret,
            );
            return Ok((secret, access_token_expires_at));
        }
        let refresh_token = refresh_token.ok_or(CodexCredentialAdminError::InvalidCredential)?;
        let tokens = self
            .refresher
            .refresh_with_proxy(&refresh_token, RefreshReason::Forced, proxy)
            .await
            .map_err(map_refresh_failure)?;
        let access_token = tokens
            .access_token
            .ok_or(CodexCredentialAdminError::InvalidCredential)?;
        let access_token_expires_at = parse_access_token_expiration(&access_token);
        let secret = CodexOAuthSecret {
            access_token: SecretString::from(access_token),
            // RT 未轮换时仍保留导入提供的 RT，保证本次补全不会丢失后续刷新能力
            refresh_token: tokens
                .refresh_token
                .map(SecretString::from)
                .or_else(|| Some(SecretString::from(refresh_token))),
            id_token: tokens.id_token.map(SecretString::from).or(id_token),
        };
        Self::record_recovery_log(
            CodexOAuthRecoveryOperation::ImportRefreshToken,
            Some(account_id.as_str()),
            &secret,
        );
        Ok((secret, access_token_expires_at))
    }
}
