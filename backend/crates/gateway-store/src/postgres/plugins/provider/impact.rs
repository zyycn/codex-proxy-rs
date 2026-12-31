//! 在配置列表的只读事务中批量汇总停用及删除平台的影响

use super::{unavailable, unsigned};
use gateway_admin::{model::plugins::catalog::ProviderImpact, ports::store::AdminStoreResult};
use sqlx::{Postgres, Transaction};
use std::collections::BTreeMap;

pub(in crate::postgres::plugins) async fn impacts(
    tx: &mut Transaction<'_, Postgres>,
    plugin_id: Option<&str>,
) -> AdminStoreResult<BTreeMap<String, ProviderImpact>> {
    // 停用后仍展示原有归属。反向沿精确映射收集间接引用，UNION 去重防止循环
    type ImpactRow = (uuid::Uuid, i64, i64, i64, Vec<String>);
    let rows: Vec<ImpactRow> = sqlx::query_as(
        "with recursive owners as (
            select instance_id,provider_kind from plugin_providers
             where instance_id is not null and ($1::text is null or plugin_id=$1)
         ), active as (
            select r.provider_kind,count(*) as requests
              from model_request_leases l join model_requests r on r.id=l.request_id
             where l.lease_expires_at>now() and r.completed_at is null
             group by r.provider_kind
         ), mapping as (
            select key, value from runtime_settings, lateral jsonb_each_text(model_mappings_json)
             where id=1
         ), aliases(instance_id, name) as (
            select o.instance_id, m.key from owners o join mapping m
              on starts_with(m.value, o.provider_kind || '/')
            union
            select a.instance_id, m.key from aliases a join mapping m on m.value=a.name
         )
         select o.instance_id,count(distinct a.id),count(g.account_group_id),coalesce(v.requests,0),
                array(select name from aliases where instance_id=o.instance_id order by name)
           from owners o left join active v on v.provider_kind=o.provider_kind
           left join provider_accounts a on a.plugin_instance_id=o.instance_id
           left join account_group_accounts g on g.provider_account_id=a.id
          group by o.instance_id,v.requests",
    )
    .bind(plugin_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(|_| unavailable())?;
    rows.into_iter()
        .map(|(id, accounts, memberships, requests, aliases)| {
            Ok((
                id.to_string(),
                ProviderImpact {
                    account_count: unsigned(accounts)?,
                    group_membership_count: unsigned(memberships)?,
                    active_request_count: unsigned(requests)?,
                    aliases,
                },
            ))
        })
        .collect()
}
