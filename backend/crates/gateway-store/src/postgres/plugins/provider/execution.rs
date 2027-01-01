//! 出站前以单个数据库快照复核冻结授权

use super::{denied, owner_id, unavailable, version};
use gateway_admin::{
    model::{plugin_provider::ProviderExecutionCheck, plugin_resources::PluginResourceOwner},
    ports::store::AdminStoreResult,
};
use gateway_core::account::AccountModelAccess;
use sqlx::{PgPool, types::Json};

pub(in crate::postgres::plugins) async fn authorize(
    pool: &PgPool,
    owner: &PluginResourceOwner,
    check: &ProviderExecutionCheck,
) -> AdminStoreResult<()> {
    // 只能在冻结时已满足条件的组内复核，授权后新加的组不能放宽在途请求
    let rows: Vec<(Json<AccountModelAccess>, Json<AccountModelAccess>)> = sqlx::query_as(
        "select a.model_access_json,g.model_access_json
           from active_plugin_providers p
           join provider_accounts a on a.plugin_instance_id=p.instance_id
           join account_group_accounts m on m.provider_account_id=a.id
           join account_groups g on g.id=m.account_group_id and g.enabled
           join client_api_key_groups b on b.account_group_id=g.id
           join client_api_keys k on k.id=b.client_api_key_id and k.enabled
          where p.instance_id=$1 and p.revision=$2 and p.artifact_sha256=$3 and p.provider_kind=$4
            and p.catalog_revision=$5 and a.id=$6 and a.enabled and a.plugin_account_revision=$7
            and a.credential_revision=$8 and a.outbound_proxy_id is not distinct from $9
            and (a.outbound_proxy_id is null or exists(
                select 1 from outbound_proxies o where o.id=a.outbound_proxy_id and o.enabled))
            and (a.access_token_expires_at is null or a.access_token_expires_at>now())
            and (a.plugin_unavailable_until is null or a.plugin_unavailable_until<=now())
            and k.id=$10 and (k.starts_at is null or k.starts_at<=now())
            and (k.expires_at is null or k.expires_at>now())
            and g.id=any($11::text[])",
    )
    .bind(owner_id(&owner.instance_id)?)
    .bind(version(owner.revision.get())?)
    .bind(&owner.artifact_sha256)
    .bind(&check.provider_id)
    .bind(version(check.catalog_revision)?)
    .bind(&check.account_id)
    .bind(version(check.account_revision)?)
    .bind(version(check.credential_revision)?)
    .bind(&check.proxy_id)
    .bind(&check.client_key_id)
    .bind(&check.group_ids)
    .fetch_all(pool)
    .await
    .map_err(|_| unavailable())?;
    if !rows.iter().any(|(account, group)| {
        account.allows_optional_model(check.model_id.as_deref())
            && group.allows_optional_model(check.model_id.as_deref())
    }) {
        return Err(denied());
    }
    Ok(())
}
