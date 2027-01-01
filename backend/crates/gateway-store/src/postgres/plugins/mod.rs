//! 插件制品、实例、来源、自有资源与私有状态的 PostgreSQL 适配入口

mod artifacts;
mod calls;
mod credentials;
mod instances;
mod mutation;
mod provider;
mod resources;
mod sources;
mod state;

pub use artifacts::PgPluginStore;

pub(super) use mutation::begin_plugin_mutation;

/// 代理已在调用方事务中锁定。只返回引用类别，不向内置账号查询暴露插件数据。
pub(super) async fn proxy_references(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ids: &[String],
) -> crate::StoreResult<std::collections::BTreeMap<String, &'static str>> {
    use gateway_admin::ports::{
        proxy::{PROXY_ARTIFACT, PROXY_UPDATE_SOURCE},
        store::PLUGIN_ACCOUNT_REFERENCE,
    };

    let rows = sqlx::query_as::<_, (String, bool, bool, bool)>(
        "select p.id,
                exists (select 1 from provider_accounts where outbound_proxy_id = p.id and plugin_instance_id is not null),
                exists (select 1 from plugin_update_sources where outbound_proxy_id = p.id),
                exists (select 1 from plugin_artifacts where outbound_proxy_id = p.id)
         from unnest($1::text[]) p(id)",
    )
    .bind(ids)
    .fetch_all(&mut **transaction)
    .await
    .map_err(|source| crate::postgres_unavailable("check plugin proxy references", source))?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, account, source, artifact)| {
            let reference = match (account, source, artifact) {
                (true, _, _) => PLUGIN_ACCOUNT_REFERENCE,
                (_, true, _) => PROXY_UPDATE_SOURCE,
                (_, _, true) => PROXY_ARTIFACT,
                _ => return None,
            };
            Some((id, reference))
        })
        .collect())
}
