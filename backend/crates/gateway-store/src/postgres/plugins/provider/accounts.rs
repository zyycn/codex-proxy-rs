//! 按实例批量读取公开事实，在管理事务内更新账号、凭据版本和分组

use super::{credential, denied, invalid, owner_id, unavailable, unsigned, version, write_error};
use chrono::{DateTime, Utc};
use gateway_admin::{
    model::{
        plugin_provider::{
            ChangeProviderGroups, DeleteProviderAccount, ProviderAccount, ProviderGroup,
            SaveProviderAccount, valid_authentication_kind,
        },
        plugin_resources::PluginResourceOwner,
    },
    ports::store::AdminStoreResult,
};
use sqlx::{PgExecutor, PgPool, Postgres, Row as _, Transaction, postgres::PgRow};

fn time(ms: Option<i64>) -> AdminStoreResult<Option<DateTime<Utc>>> {
    ms.map(|v| DateTime::from_timestamp_millis(v).ok_or_else(invalid))
        .transpose()
}

fn decode(row: PgRow) -> Result<ProviderAccount, sqlx::Error> {
    Ok(ProviderAccount {
        account_id: row.try_get("id")?,
        resource_key: row.try_get("plugin_resource_key")?,
        name: row.try_get("name")?,
        enabled: row.try_get("enabled")?,
        authentication_kind: row.try_get("authentication_kind")?,
        credential_revision: row
            .try_get::<i64, _>("credential_revision")?
            .cast_unsigned(),
        revision: row
            .try_get::<i64, _>("plugin_account_revision")?
            .cast_unsigned(),
        group_ids: row.try_get("group_ids")?,
        max_concurrency: row
            .try_get::<Option<i64>, _>("concurrency_limit")?
            .unwrap_or_default()
            .try_into()
            .map_err(|_| sqlx::Error::Protocol("invalid concurrency limit".into()))?,
        requests_per_minute: row
            .try_get::<i64, _>("rpm_limit")?
            .try_into()
            .map_err(|_| sqlx::Error::Protocol("invalid RPM limit".into()))?,
        proxy_id: row.try_get("outbound_proxy_id")?,
        expires_at_ms: row
            .try_get::<Option<DateTime<Utc>>, _>("access_token_expires_at")?
            .map(|date| date.timestamp_millis()),
        unavailable_until_ms: row
            .try_get::<Option<DateTime<Utc>>, _>("plugin_unavailable_until")?
            .map(|date| date.timestamp_millis()),
    })
}

// 仅返回当前实例所拥有的账号，不把无效实例或已撤销的授权解释为空列表
async fn load(
    db: impl PgExecutor<'_>,
    owner: &PluginResourceOwner,
    key: Option<&str>,
    account_id: Option<&str>,
) -> AdminStoreResult<Vec<ProviderAccount>> {
    let rows = sqlx::query(
        "select a.id,a.plugin_resource_key,a.name,a.enabled,a.authentication_kind,
                a.credential_revision,a.plugin_account_revision,a.concurrency_limit,a.rpm_limit,
                a.outbound_proxy_id,a.access_token_expires_at,a.plugin_unavailable_until,
                array(select account_group_id from account_group_accounts
                      where provider_account_id=a.id order by account_group_id) as group_ids
           from active_plugin_providers p left join provider_accounts a
             on a.plugin_instance_id=p.instance_id
             and ($4::text is null or a.plugin_resource_key=$4) and ($5::text is null or a.id=$5)
          where p.instance_id=$1 and p.revision=$2 and p.artifact_sha256=$3
          order by a.id",
    )
    .bind(owner_id(&owner.instance_id)?)
    .bind(version(owner.revision.get())?)
    .bind(&owner.artifact_sha256)
    .bind(key)
    .bind(account_id)
    .fetch_all(db)
    .await
    .map_err(|_| unavailable())?;
    let first = rows.first().ok_or_else(denied)?;
    if first
        .try_get::<Option<&str>, _>("id")
        .map_err(|_| unavailable())?
        .is_none()
    {
        return Ok(vec![]);
    }
    rows.into_iter()
        .map(decode)
        .collect::<Result<_, _>>()
        .map_err(|_| unavailable())
}

pub(in crate::postgres::plugins) async fn list_accounts(
    pool: &PgPool,
    owner: &PluginResourceOwner,
) -> AdminStoreResult<Vec<ProviderAccount>> {
    load(pool, owner, None, None).await
}

// 管理页重提相同事实时不打断在途请求，也不发布空的配置变更
fn unchanged(existing: &ProviderAccount, command: &SaveProviderAccount) -> bool {
    command.credential.is_none()
        && existing.name == command.name
        && existing.enabled == command.enabled
        && existing.max_concurrency == command.max_concurrency
        && existing.requests_per_minute == command.requests_per_minute
        && existing.proxy_id == command.proxy_id
        && existing.expires_at_ms == command.expires_at_ms
        && existing.unavailable_until_ms == command.unavailable_until_ms
}

pub(in crate::postgres::plugins) async fn save(
    tx: &mut Transaction<'_, Postgres>,
    owner: &PluginResourceOwner,
    command: SaveProviderAccount,
) -> AdminStoreResult<(ProviderAccount, bool)> {
    if !valid_authentication_kind(&command.authentication_kind) {
        return Err(invalid());
    }
    let instance = owner_id(&owner.instance_id)?;
    let existing = load(&mut **tx, owner, Some(&command.resource_key), None)
        .await?
        .pop();
    let account_id = match (existing, command.expected_revision) {
        (Some(existing), None) => return Ok((existing, false)),
        (None, None) => {
            let id = format!("acct_{}", uuid::Uuid::now_v7().simple());
            let document = credential::document(command.credential.as_ref().ok_or_else(invalid)?)?;
            // 用本次配置版本作为账号初始版本，删除重建后旧资源键不能命中新账号
            sqlx::query(
                "insert into provider_accounts(id,provider_kind,plugin_instance_id,plugin_resource_key,
                   plugin_account_revision,provider_credentials_json,name,enabled,authentication_kind,
                   has_refresh_token,credential_state,
                   concurrency_limit,rpm_limit,outbound_proxy_id,access_token_expires_at,
                   plugin_unavailable_until,credential_observed_at,created_at,updated_at)
                 select $1,p.provider_kind,$2,$3,s.config_revision+1,$4,$5,$6,$7,
                   false,'ready',nullif($8,0::bigint),$9,$10,$11,$12,now(),now(),now()
                 from plugin_providers p cross join runtime_settings s
                 where p.instance_id=$2 and s.id=1")
                .bind(&id).bind(instance).bind(&command.resource_key).bind(document)
                .bind(&command.name).bind(command.enabled).bind(&command.authentication_kind)
                .bind(i64::from(command.max_concurrency)).bind(i64::from(command.requests_per_minute))
                .bind(&command.proxy_id).bind(time(command.expires_at_ms)?).bind(time(command.unavailable_until_ms)?)
                .execute(&mut **tx).await.map_err(write_error)?;
            id
        }
        (Some(existing), Some(expected)) if existing.revision == expected => {
            if existing.authentication_kind != command.authentication_kind
                && command.credential.is_none()
            {
                return Err(invalid());
            }
            if unchanged(&existing, &command) {
                return Ok((existing, false));
            }
            let id = existing.account_id;
            let document = command
                .credential
                .as_ref()
                .map(credential::document)
                .transpose()?;
            sqlx::query(
                "update provider_accounts set name=$3,enabled=$4,authentication_kind=$5,
                   concurrency_limit=nullif($6,0::bigint),rpm_limit=$7,outbound_proxy_id=$8,
                   access_token_expires_at=$9,plugin_unavailable_until=$10,updated_at=greatest(updated_at,now()),
                   provider_credentials_json=coalesce($11,provider_credentials_json),
                   credential_revision=credential_revision+($11::jsonb is not null)::int,
                   credential_observed_at=case when $11 is null then credential_observed_at else now() end,
                   plugin_account_revision=plugin_account_revision+1
                 where plugin_instance_id=$1 and id=$2 and plugin_account_revision=$12
                 returning id")
                .bind(instance).bind(&id).bind(command.name).bind(command.enabled).bind(command.authentication_kind)
                .bind(i64::from(command.max_concurrency)).bind(i64::from(command.requests_per_minute))
                .bind(command.proxy_id).bind(time(command.expires_at_ms)?).bind(time(command.unavailable_until_ms)?)
                .bind(document).bind(version(expected)?)
                .fetch_optional(&mut **tx).await.map_err(write_error)?.ok_or_else(denied)?;
            id
        }
        _ => return Err(denied()),
    };
    let account = load(&mut **tx, owner, None, Some(&account_id))
        .await?
        .pop()
        .ok_or_else(denied)?;
    Ok((account, true))
}

pub(in crate::postgres::plugins) async fn delete(
    tx: &mut Transaction<'_, Postgres>,
    owner: &PluginResourceOwner,
    command: &DeleteProviderAccount,
) -> AdminStoreResult<()> {
    // 显式账号集合清成空数组会变成全量授权，必须由发布者先修改目录
    let result=sqlx::query(
        "delete from provider_accounts a using plugin_providers p
         where a.plugin_instance_id=$1 and a.id=$2 and a.plugin_account_revision=$3 and p.instance_id=$1
           and not exists(select 1 from jsonb_array_elements(p.models_json) as model
                          where model->'account_ids' ? $2)")
        .bind(owner_id(&owner.instance_id)?).bind(&command.account_id).bind(version(command.expected_revision)?)
        .execute(&mut **tx).await.map_err(write_error)?;
    if result.rows_affected() != 1 {
        return Err(denied());
    }
    Ok(())
}

pub(in crate::postgres::plugins) async fn list_groups(
    pool: &PgPool,
    owner: &PluginResourceOwner,
) -> AdminStoreResult<Vec<ProviderGroup>> {
    type GroupRow = (Option<String>, Option<String>, Option<bool>, i64);
    let rows: Vec<GroupRow> = sqlx::query_as(
        "select g.id,g.name,g.enabled,count(k.client_api_key_id)
         from active_plugin_providers p left join account_groups g on true
         left join client_api_key_groups k on k.account_group_id=g.id
         where p.instance_id=$1 and p.revision=$2 and p.artifact_sha256=$3
         group by g.id order by g.name,g.id",
    )
    .bind(owner_id(&owner.instance_id)?)
    .bind(version(owner.revision.get())?)
    .bind(&owner.artifact_sha256)
    .fetch_all(pool)
    .await
    .map_err(|_| unavailable())?;
    if rows.is_empty() {
        return Err(denied());
    }
    Ok(rows
        .into_iter()
        .filter_map(|(id, name, enabled, count)| {
            Some(ProviderGroup {
                id: id?,
                name: name?,
                enabled: enabled?,
                key_count: count.cast_unsigned(),
            })
        })
        .collect())
}

pub(in crate::postgres::plugins) async fn change_groups(
    tx: &mut Transaction<'_, Postgres>,
    owner: &PluginResourceOwner,
    command: &ChangeProviderGroups,
) -> AdminStoreResult<(ProviderAccount, bool)> {
    let id = &command.account_id;
    let instance = owner_id(&owner.instance_id)?;
    let mut account = load(&mut **tx, owner, None, Some(id))
        .await?
        .pop()
        .ok_or_else(denied)?;
    if account.revision != command.expected_revision {
        return Err(denied());
    }
    let mut groups = command.group_ids.clone();
    groups.sort_unstable();
    if groups.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(invalid());
    }
    if groups == account.group_ids {
        return Ok((account, false));
    }
    sqlx::query("delete from account_group_accounts where provider_account_id=$1 and not (account_group_id=any($2))")
        .bind(id).bind(&groups).execute(&mut **tx).await.map_err(write_error)?;
    sqlx::query(
        "insert into account_group_accounts(account_group_id,provider_account_id,created_at)
                 select group_id,$1,now() from unnest($2::text[]) group_id on conflict do nothing",
    )
    .bind(id)
    .bind(&groups)
    .execute(&mut **tx)
    .await
    .map_err(write_error)?;
    let revision:i64=sqlx::query_scalar(
        "update provider_accounts set plugin_account_revision=plugin_account_revision+1,updated_at=greatest(updated_at,now())
         where plugin_instance_id=$1 and id=$2 and plugin_account_revision=$3 returning plugin_account_revision")
        .bind(instance).bind(id).bind(version(account.revision)?)
        .fetch_optional(&mut **tx).await.map_err(write_error)?.ok_or_else(denied)?;
    account.revision = unsigned(revision)?;
    account.group_ids = groups;
    Ok((account, true))
}
