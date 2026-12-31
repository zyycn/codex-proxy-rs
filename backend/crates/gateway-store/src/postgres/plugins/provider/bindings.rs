//! 按平台实例、客户端 Key 和任务摘要固定原账号，执行授权另行复核

use super::{denied, owner_id, unavailable, version, write_error};
use gateway_admin::{model::plugin_resources::PluginResourceOwner, ports::store::AdminStoreResult};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

pub(in crate::postgres::plugins) async fn endpoint_account(
    pool: &PgPool,
    owner: &PluginResourceOwner,
    key_id: &str,
    task: &str,
) -> AdminStoreResult<Option<String>> {
    let digest = Sha256::digest(task.as_bytes());
    sqlx::query_scalar(
        "select b.provider_account_id from active_plugin_providers p
         left join plugin_endpoint_accounts b on b.instance_id=p.instance_id
            and b.client_api_key_id=$4 and b.task_digest=$5
         where p.instance_id=$1 and p.revision=$2 and p.artifact_sha256=$3",
    )
    .bind(owner_id(&owner.instance_id)?)
    .bind(version(owner.revision.get())?)
    .bind(&owner.artifact_sha256)
    .bind(key_id)
    .bind(digest.as_slice())
    .fetch_optional(pool)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(denied)
}

pub(in crate::postgres::plugins) async fn bind_endpoint_account(
    pool: &PgPool,
    owner: &PluginResourceOwner,
    key_id: &str,
    task: &str,
    account_id: &str,
) -> AdminStoreResult<()> {
    // 由主键仲裁并发完成事件，冲突时绝不替换已提交的账号
    let digest = Sha256::digest(task.as_bytes());
    let result = sqlx::query(
        "insert into plugin_endpoint_accounts (
            instance_id,client_api_key_id,task_digest,provider_account_id
         )
         select p.instance_id,$4,$5,a.id
           from active_plugin_providers p join provider_accounts a on a.plugin_instance_id=p.instance_id
          where p.instance_id=$1 and p.revision=$2 and p.artifact_sha256=$3 and a.id=$6
         on conflict (instance_id,client_api_key_id,task_digest) do update
           set provider_account_id=excluded.provider_account_id
         where plugin_endpoint_accounts.provider_account_id=excluded.provider_account_id",
    )
    .bind(owner_id(&owner.instance_id)?)
    .bind(version(owner.revision.get())?)
    .bind(&owner.artifact_sha256)
    .bind(key_id)
    .bind(digest.as_slice())
    .bind(account_id)
    .execute(pool)
    .await
    .map_err(write_error)?;
    if result.rows_affected() != 1 {
        return Err(denied());
    }
    Ok(())
}
