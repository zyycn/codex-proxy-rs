//! 概览所需的账号状态与并发事实

use gateway_admin::model::{Revision, observability::DashboardAccount};

pub(crate) async fn load_account_statuses<'e, E: sqlx::Executor<'e, Database = sqlx::Postgres>>(
    executor: E,
) -> crate::StoreResult<Vec<DashboardAccount>> {
    use super::rows::{account_status_facts_from_row, get};
    let rows = sqlx::query(
        "select a.id, a.enabled and (p.enabled or p.disabled_policy is distinct from 'pause_requests') as enabled,
                quota_paused, concurrency_limit, credential_revision, quota_observed_at, credential_state, access_token_expires_at,
                quota_access_state, quota_evidence, quota_access_observed_at, quota_reset_at, quota_exhaustion_deadline, quota_group_limited_until, quota_limit_window_minutes,
                last_error_reason, last_error_message
         from builtin_provider_accounts a
         left join outbound_proxies p on p.id = a.outbound_proxy_id",
    )
    .fetch_all(executor)
    .await
    .map_err(|source| crate::postgres_unavailable("load account status facts", source))?;
    rows.iter()
        .map(|row| {
            let concurrency_limit = get::<Option<i64>>(row, "concurrency_limit")?
                .map(|value| {
                    u32::try_from(value)
                        .ok()
                        .and_then(gateway_core::account::AccountConcurrencyLimit::new)
                        .ok_or_else(|| super::invalid("invalid concurrency_limit"))
                })
                .transpose()?;
            let revision = super::to_u64(get(row, "credential_revision")?)?;
            Ok(DashboardAccount {
                credential_revision: Revision::new(revision)
                    .map_err(|_| super::invalid("invalid credential revision"))?,
                quota_version: if concurrency_limit.is_none() {
                    super::quota_version_from_row(row)?
                } else {
                    None
                },
                id: get(row, "id")?,
                concurrency_limit,
                facts: account_status_facts_from_row(row)?,
            })
        })
        .collect()
}
