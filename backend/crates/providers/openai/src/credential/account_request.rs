//! 后台账号请求共用的凭据快照，出口、路由声明与设备身份绑定到同一账号

use gateway_core::account::ProviderAccount;
use secrecy::{ExposeSecret as _, SecretString};

use super::{
    CodexCredentialDataError, CodexCredentialRepository, CodexOAuthSecret, CodexRuntimeCredential,
    CredentialRepositoryError,
};
use crate::transport::{CodexBackendClient, CodexClientResult, CodexRequestContext};

pub(super) struct AccountRequestIdentity {
    pub(super) account: ProviderAccount,
    authorization: SecretString,
    installation_id: String,
    fedramp_routing: bool,
}

impl CodexCredentialRepository {
    pub(super) async fn load_account_request_identity(
        &self,
        account: ProviderAccount,
    ) -> Result<AccountRequestIdentity, CredentialRepositoryError> {
        let credential = self.load_runtime_credential(&account).await?;
        Ok(AccountRequestIdentity::new(account, credential)?)
    }
}

impl AccountRequestIdentity {
    pub(super) fn new(
        account: ProviderAccount,
        credential: CodexRuntimeCredential,
    ) -> Result<Self, CodexCredentialDataError> {
        Ok(Self {
            account,
            authorization: credential.authentication.authorization_header()?,
            installation_id: credential.installation_id,
            fedramp_routing: credential
                .authentication
                .oauth()
                .is_some_and(CodexOAuthSecret::has_fedramp_routing_claim),
        })
    }

    pub(super) fn client(
        &self,
        client: &CodexBackendClient,
    ) -> CodexClientResult<CodexBackendClient> {
        Ok(client
            .for_account(&self.account)?
            .with_fedramp_routing(self.fedramp_routing))
    }

    pub(super) fn context<'a>(&'a self, request_id: &'a str) -> CodexRequestContext<'a> {
        CodexRequestContext::auxiliary(
            self.authorization.expose_secret(),
            self.account.upstream_account_id(),
            request_id,
            Some(&self.installation_id),
        )
    }
}
