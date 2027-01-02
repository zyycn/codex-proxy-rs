//! 登录设备的请求身份、响应校验与登出流程回归入口

mod response;
mod service;

use crate::support::{MemoryAccountStore, profile, secret};
use chrono::Utc;
use gateway_admin::ports::provider::ProviderAdmin;
use gateway_core::account::ProviderAccountId;
use provider_openai::credential::ImportCodexOAuthCredential;
use serde_json::{Value, json};
use std::sync::Arc;
use wiremock::MockServer;

async fn service(
    server: &MockServer,
    token: &str,
) -> (
    Arc<dyn ProviderAdmin>,
    ProviderAccountId,
    Arc<MemoryAccountStore>,
) {
    let store = Arc::new(MemoryAccountStore::default());
    store
        .seed_oauth_credential(ImportCodexOAuthCredential {
            account_id: "acct_devices".into(),
            name: "Device fixture".into(),
            secret: secret(token),
            verified_account: profile("upstream-devices"),
            next_refresh_at: Some(Utc::now() + chrono::Duration::minutes(30)),
            enabled: true,
        })
        .await;
    let bundle = crate::admin::initialized_test_bundle(store.clone(), server.uri()).await;
    (
        bundle.admin,
        ProviderAccountId::new("acct_devices").unwrap(),
        store,
    )
}

fn row(session: &str, current: bool) -> Value {
    json!({"session_id":session,"display_name":"Desktop","platform":"Linux","is_current_device":current,
        "is_trusted_device":false,"app_sessions":[],"last_signed_in_timestamp_second":1798100000,
        "last_signed_in_city":"Example City","last_signed_in_region_code":"","last_signed_in_country":"US"})
}
