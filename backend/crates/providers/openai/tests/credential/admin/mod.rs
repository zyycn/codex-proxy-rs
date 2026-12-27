//! OpenAI 账号文件与导入身份验证共用的令牌夹具

mod document;
mod import;

use std::sync::Arc;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use provider_openai::credential::CodexCredentialAdminService;
use provider_openai::credential::token_client::{
    RefreshFailure, RefreshReason, TokenPair, TokenRefresher,
};

use crate::support::{TestLeaseCoordinator, runtime_policy};

fn direct_import_service() -> CodexCredentialAdminService {
    CodexCredentialAdminService::new(
        Arc::new(UnusedRefresher),
        Arc::new(TestLeaseCoordinator::default()),
        runtime_policy(),
        Arc::new(crate::RecordingDiagnostics::default()),
    )
}

struct UnusedRefresher;

struct SuccessfulImportRefresher;

#[async_trait]
impl TokenRefresher for UnusedRefresher {
    async fn refresh(
        &self,
        _refresh_token: &str,
        _: RefreshReason,
    ) -> Result<TokenPair, RefreshFailure> {
        panic!("a direct access-token import must not refresh its refresh token")
    }
}

#[async_trait]
impl TokenRefresher for SuccessfulImportRefresher {
    async fn refresh(
        &self,
        refresh_token: &str,
        reason: RefreshReason,
    ) -> Result<TokenPair, RefreshFailure> {
        assert_eq!(reason, RefreshReason::Forced);
        assert_eq!(refresh_token, "rt-only");
        Ok(TokenPair {
            access_token: Some(test_jwt(serde_json::json!({
                "https://api.openai.com/auth": {"chatgpt_user_id": "refreshed-user"}
            }))),
            refresh_token: None,
            id_token: None,
        })
    }
}

fn test_jwt(payload: serde_json::Value) -> String {
    format!(
        "unverified-header.{}.unverified-signature",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).expect("test JWT payload"))
    )
}
