//! CPR 文件的公共账号字段。凭据与连接参数的具体类型由各 Provider 决定

use gateway_core::account::{AccountModelAccess, ProviderAccount};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 内置平台凭据快照的版本，与文件信封版本独立
pub const CREDENTIAL_SCHEMA_VERSION: u32 = 2;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileAccount<T = Value, C = Value> {
    pub authentication_kind: String,
    #[serde(default)]
    pub label: String,
    pub email: Option<String>,
    pub user_id: Option<String>,
    pub account_id: Option<String>,
    pub plan_type: Option<String>,
    pub credentials: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection: Option<C>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_access: Option<AccountModelAccess>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outbound_proxy_url: Option<String>,
}

impl FileAccount {
    #[must_use]
    pub fn new(account: &ProviderAccount, credentials: Value, connection: Option<Value>) -> Self {
        Self {
            authentication_kind: account.authentication_kind().to_owned(),
            label: account.name().to_owned(),
            email: account.email().map(str::to_owned),
            user_id: account.upstream_user_id().map(str::to_owned),
            account_id: account.upstream_account_id().map(str::to_owned),
            plan_type: account.plan_type().map(str::to_owned),
            credentials,
            connection,
            model_access: Some(account.model_access().clone()),
            outbound_proxy_url: account.outbound_proxy().map(|p| p.expose_url().to_owned()),
        }
    }
}
