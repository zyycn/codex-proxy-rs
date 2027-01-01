//! 按平台实例、客户端 Key 和任务摘要固定原账号，执行授权另行复核

use super::{denied, owner_id, unavailable, version, write_error};
use gateway_admin::{
    model::{plugin_provider::EndpointAccountBinding, plugin_resources::PluginResourceOwner},
    ports::store::AdminStoreResult,
};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::num::NonZeroU32;

pub(in crate::postgres::plugins) async fn endpoint_account(
    pool: &PgPool,
    owner: &PluginResourceOwner,
    key_id: &str,
    task: &str,
) -> AdminStoreResult<Option<EndpointAccountBinding>> {
    let digest = Sha256::digest(task.as_bytes());
    // xmin 仅在一次调用内用于条件删除，同账号同任务重建也会得到新的行版本
    let (account_id, row_version) = sqlx::query_as::<_, (Option<String>, Option<i64>)>(
        "select b.provider_account_id,b.xmin::text::bigint from active_plugin_providers p
         left join plugin_endpoint_accounts b on b.instance_id=p.instance_id
            and b.client_api_key_id=$4 and b.task_digest=$5 and b.expires_at>now()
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
    .ok_or_else(denied)?;
    Ok(account_id
        .zip(row_version)
        .map(|(account_id, version)| EndpointAccountBinding {
            account_id,
            version,
        }))
}

pub(in crate::postgres::plugins) async fn bind_endpoint_account(
    pool: &PgPool,
    owner: &PluginResourceOwner,
    key_id: &str,
    task: &str,
    account_id: &str,
    ttl_seconds: NonZeroU32,
) -> AdminStoreResult<()> {
    let digest = Sha256::digest(task.as_bytes());
    // 过期行可直接复用，避免任务能否重建取决于清理批次
    // 冲突后锁定并复核原行，不能凭语句开始时的旧快照确认已删除又重建的任务
    let result = sqlx::query_scalar::<_, Option<bool>>(
        "with candidate as (
           select p.instance_id,a.id from active_plugin_providers p
           join provider_accounts a on a.plugin_instance_id=p.instance_id
           where p.instance_id=$1 and p.revision=$2 and p.artifact_sha256=$3 and a.id=$6
         ), saved as (
           insert into plugin_endpoint_accounts (
             instance_id,client_api_key_id,task_digest,provider_account_id,expires_at
           )
           select instance_id,$4,$5,id,now()+$7 * interval '1 second' from candidate
           on conflict (instance_id,client_api_key_id,task_digest) do update
             set provider_account_id=excluded.provider_account_id,expires_at=excluded.expires_at
           where plugin_endpoint_accounts.expires_at<=now()
           returning true as accepted
         )
         select coalesce((select accepted from saved), (
           select b.provider_account_id=c.id from candidate c
           join plugin_endpoint_accounts b on b.instance_id=c.instance_id
           where b.client_api_key_id=$4 and b.task_digest=$5 and b.expires_at>now()
           for key share of b
         ))",
    )
    .bind(owner_id(&owner.instance_id)?)
    .bind(version(owner.revision.get())?)
    .bind(&owner.artifact_sha256)
    .bind(key_id)
    .bind(digest.as_slice())
    .bind(account_id)
    .bind(f64::from(ttl_seconds.get()))
    .fetch_one(pool)
    .await
    .map_err(write_error)?;
    // 常规重复确认复用语句快照，既不续期也不重写行。并发胜者尚不可见时再用新快照检查
    let accepted = match result {
        Some(accepted) => accepted,
        None => endpoint_account(pool, owner, key_id, task)
            .await?
            .is_some_and(|binding| binding.account_id == account_id),
    };
    if accepted { Ok(()) } else { Err(denied()) }
}

pub(in crate::postgres::plugins) async fn release_endpoint_account(
    pool: &PgPool,
    owner: &PluginResourceOwner,
    key_id: &str,
    task: &str,
    binding: &EndpointAccountBinding,
) -> AdminStoreResult<()> {
    let digest = Sha256::digest(task.as_bytes());
    // 只有当前实例可幂等释放，旧代调用不能把身份失效误报为已释放
    let authorized: bool = sqlx::query_scalar(
        "with active as materialized (
           select instance_id from active_plugin_providers
           where instance_id=$1 and revision=$2 and artifact_sha256=$3
         ), released as (
           delete from plugin_endpoint_accounts b
           where b.instance_id=(select instance_id from active)
             and b.client_api_key_id=$4 and b.task_digest=$5
             and b.provider_account_id=$6 and b.xmin::text::bigint=$7
         )
         select exists (select from active)",
    )
    .bind(owner_id(&owner.instance_id)?)
    .bind(version(owner.revision.get())?)
    .bind(&owner.artifact_sha256)
    .bind(key_id)
    .bind(digest.as_slice())
    .bind(&binding.account_id)
    .bind(binding.version)
    .fetch_one(pool)
    .await
    .map_err(write_error)?;
    if authorized { Ok(()) } else { Err(denied()) }
}
