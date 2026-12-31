//! 插件自有凭据复用账号 JSONB 文档，仅在精确归属和版本匹配时读取

use super::{denied, invalid, owner_id, unavailable, version};
use gateway_admin::{
    model::{
        plugin_provider::{ProviderCredential, ProviderCredentialRequest},
        plugin_resources::PluginResourceOwner,
    },
    ports::store::AdminStoreResult,
};
use secrecy::ExposeSecret as _;
use serde_json::value::RawValue;
use sqlx::{PgPool, types::Json};

// 不解读插件私有字段，借用原始文档写入，避免将材料复制到诊断错误中
pub(super) fn document(secret: &ProviderCredential) -> AdminStoreResult<Json<&RawValue>> {
    let raw = serde_json::from_str::<&RawValue>(secret.expose_secret()).map_err(|_| invalid())?;
    if !raw.get().starts_with('{') {
        return Err(invalid());
    }
    Ok(Json(raw))
}

// 切换版本时只取已使用的认证方式，包含停用账号，不扫描凭据正文
pub(in crate::postgres::plugins) async fn authentication_kinds(
    pool: &PgPool,
    instance_id: &str,
) -> AdminStoreResult<Vec<String>> {
    sqlx::query_scalar(
        "select distinct authentication_kind from provider_accounts
                        where plugin_instance_id=$1 order by authentication_kind",
    )
    .bind(owner_id(instance_id)?)
    .fetch_all(pool)
    .await
    .map_err(|_| unavailable())
}

pub(in crate::postgres::plugins) async fn read_credential(
    pool: &PgPool,
    owner: &PluginResourceOwner,
    request: ProviderCredentialRequest,
) -> AdminStoreResult<ProviderCredential> {
    let data: String = sqlx::query_scalar(
        "select a.provider_credentials_json::text from active_plugin_providers p
         join provider_accounts a on a.plugin_instance_id=p.instance_id
         where p.instance_id=$1 and p.revision=$2 and p.artifact_sha256=$3
           and a.id=$4 and a.credential_revision=$5",
    )
    .bind(owner_id(&owner.instance_id)?)
    .bind(version(owner.revision.get())?)
    .bind(&owner.artifact_sha256)
    .bind(&request.account_id)
    .bind(version(request.credential_revision)?)
    .fetch_optional(pool)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(denied)?;
    Ok(data.into())
}
