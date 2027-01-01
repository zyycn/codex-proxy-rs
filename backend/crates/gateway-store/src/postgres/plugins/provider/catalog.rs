//! 在同一快照读取模型和账号归属，按版本原子替换实例目录

use super::{denied, owner_id, unavailable, unsigned, version, write_error};
use gateway_admin::{
    model::{
        plugin_provider::{
            ProviderCatalog, ProviderModel, ProviderSnapshot, PublishProviderModels,
        },
        plugin_resources::PluginResourceOwner,
    },
    ports::store::AdminStoreResult,
};
use sqlx::{PgPool, Postgres, Transaction, types::Json};
use std::collections::BTreeSet;

// 准备的新实例可能尚未提交，首次注册使用制品默认模型
pub(in crate::postgres::plugins) async fn snapshot(
    pool: &PgPool,
    instance_id: &str,
) -> AdminStoreResult<ProviderSnapshot> {
    let row: Option<(i64, Json<Vec<ProviderModel>>,Vec<String>)> = sqlx::query_as(
        "select catalog_revision, models_json, array(
             select a.id from provider_accounts a where a.plugin_instance_id=p.instance_id order by a.id)
         from plugin_providers p where instance_id=$1")
        .bind(owner_id(instance_id)?).fetch_optional(pool).await.map_err(|_|unavailable())?;
    let Some((revision, Json(models), account_ids)) = row else {
        return Ok(ProviderSnapshot::default());
    };
    Ok(ProviderSnapshot {
        catalog: ProviderCatalog {
            revision: unsigned(revision)?,
            models,
        },
        account_ids,
    })
}

pub(in crate::postgres::plugins) async fn catalog(
    pool: &PgPool,
    owner: &PluginResourceOwner,
) -> AdminStoreResult<ProviderCatalog> {
    let (revision, Json(models)): (i64, Json<Vec<ProviderModel>>) = sqlx::query_as(
        "select catalog_revision,models_json from active_plugin_providers
         where instance_id=$1 and revision=$2 and artifact_sha256=$3",
    )
    .bind(owner_id(&owner.instance_id)?)
    .bind(version(owner.revision.get())?)
    .bind(&owner.artifact_sha256)
    .fetch_optional(pool)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(denied)?;
    Ok(ProviderCatalog {
        revision: unsigned(revision)?,
        models,
    })
}

pub(in crate::postgres::plugins) async fn publish(
    tx: &mut Transaction<'_, Postgres>,
    owner: &PluginResourceOwner,
    command: PublishProviderModels,
) -> AdminStoreResult<(ProviderCatalog, bool)> {
    let accounts = command
        .models
        .iter()
        .flat_map(|m| m.account_ids.iter().map(String::as_str))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let instance = owner_id(&owner.instance_id)?;
    let row: Option<Json<Vec<ProviderModel>>> = sqlx::query_scalar(
        "select models_json from plugin_providers where instance_id=$1 and catalog_revision=$2
         and (select count(*) from provider_accounts where plugin_instance_id=$1
              and id=any($3::text[]))=cardinality($3::text[])
         for update",
    )
    .bind(instance)
    .bind(version(command.expected_revision)?)
    .bind(&accounts)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| unavailable())?;
    let current = row.ok_or_else(denied)?.0;
    // 首次主动发布空目录也应覆盖注册默认值
    let changed = command.expected_revision == 0 || current != command.models;
    let revision = if changed {
        let revision: i64 = sqlx::query_scalar(
            "update plugin_providers set catalog_revision=catalog_revision+1, models_json=$2
             where instance_id=$1 returning catalog_revision",
        )
        .bind(instance)
        .bind(Json(&command.models))
        .fetch_one(&mut **tx)
        .await
        .map_err(write_error)?;
        unsigned(revision)?
    } else {
        command.expected_revision
    };
    Ok((
        ProviderCatalog {
            revision,
            models: command.models,
        },
        changed,
    ))
}
