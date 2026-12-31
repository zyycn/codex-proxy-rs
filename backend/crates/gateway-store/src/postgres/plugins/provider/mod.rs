//! 插件平台的事务登记、账号所有权、目录与执行授权

mod accounts;
mod bindings;
mod catalog;
mod credential;
mod execution;
mod impact;

pub(super) use impact::impacts;

use gateway_admin::{
    model::{plugin_provider::valid_provider_id, plugins::instances::PluginInstance},
    ports::store::{AdminStoreError, AdminStoreErrorKind, AdminStoreResult},
};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

pub(super) use accounts::{change_groups, delete, list_accounts, list_groups, save};
pub(super) use bindings::{bind_endpoint_account, endpoint_account, release_endpoint_account};
pub(super) use catalog::{catalog, publish, snapshot};
pub(super) use credential::{authentication_kinds, read_credential};
pub(super) use execution::authorize;

fn denied() -> AdminStoreError {
    AdminStoreError::new(
        AdminStoreErrorKind::Conflict,
        "plugin provider",
        "plugin provider ownership, version or access changed",
    )
}

fn unavailable() -> AdminStoreError {
    AdminStoreError::new(
        AdminStoreErrorKind::Unavailable,
        "plugin provider",
        "plugin provider store is unavailable",
    )
}

fn invalid() -> AdminStoreError {
    AdminStoreError::new(
        AdminStoreErrorKind::Invalid,
        "plugin provider",
        "invalid plugin provider resource",
    )
}

fn write_error(error: sqlx::Error) -> AdminStoreError {
    match error.as_database_error() {
        Some(cause) if cause.is_unique_violation() || cause.is_foreign_key_violation() => denied(),
        Some(cause) if cause.is_check_violation() => invalid(),
        _ => unavailable(),
    }
}

fn owner_id(id: &str) -> AdminStoreResult<Uuid> {
    Uuid::parse_str(id).map_err(|_| denied())
}

fn version(n: u64) -> AdminStoreResult<i64> {
    n.try_into().map_err(|_| denied())
}

fn unsigned(n: i64) -> AdminStoreResult<u64> {
    n.try_into().map_err(|_| unavailable())
}

// 首次启用占用名称，升级必须保持平台和插件身份
pub(super) async fn register(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    instance: &PluginInstance,
    provides_platform: bool,
) -> AdminStoreResult<()> {
    if !provides_platform {
        let owned: bool = sqlx::query_scalar(
            "select exists(select 1 from plugin_providers where instance_id=$1)",
        )
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(|_| unavailable())?;
        return if owned { Err(denied()) } else { Ok(()) };
    }
    let provider = instance
        .configuration
        .get("provider_id")
        .and_then(|id| id.as_str())
        .filter(|id| valid_provider_id(id))
        .ok_or_else(invalid)?;
    let result = sqlx::query(
        "insert into plugin_providers (provider_kind,instance_id,plugin_id)
         select $1,$2,plugin_id from plugin_artifacts where sha256=$3
         on conflict (provider_kind) do update set instance_id=excluded.instance_id
         where plugin_providers.instance_id=excluded.instance_id and plugin_providers.plugin_id=excluded.plugin_id",
    )
        .bind(provider).bind(id).bind(&instance.artifact_sha256).execute(&mut **tx).await.map_err(write_error)?;
    if result.rows_affected() != 1 {
        return Err(denied());
    }
    Ok(())
}

// 仅由已停用实例的删除事务调用，外键回收组成员并保留不再可用的平台名称
pub(super) async fn retire(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> AdminStoreResult<()> {
    // 本节点的 Runtime 看不到其他节点的旧流，按平台而非现存账号复核共享请求租约
    let busy: bool = sqlx::query_scalar(
        "select exists(
             select 1 from plugin_providers p
             join model_requests r on r.provider_kind=p.provider_kind
             join model_request_leases l on l.request_id=r.id
             where p.instance_id=$1 and l.lease_expires_at>now() and r.completed_at is null
         )",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|_| unavailable())?;
    if busy {
        return Err(AdminStoreError::new(
            AdminStoreErrorKind::Conflict,
            "plugin provider",
            "插件平台仍有请求正在排空，请稍后再删除",
        ));
    }
    sqlx::query("delete from provider_accounts where plugin_instance_id=$1")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(write_error)?;
    sqlx::query(
        "update plugin_providers set models_json='[]', catalog_revision=0 where instance_id=$1",
    )
    .bind(id)
    .execute(&mut **tx)
    .await
    .map_err(write_error)?;
    Ok(())
}
