//! 额度快照的轻量版本读取与连接校验，不解释额度正文

use super::super::*;
use gateway_core::account::{QuotaObservationVersion, UpstreamConnection};

pub(in crate::postgres::provider_accounts) async fn provider_versions(
    repository: &PgProviderAccountRepository,
    provider: &ProviderKind,
) -> Result<Vec<(QuotaObservationVersion, String)>, CoreStoreError> {
    let rows = sqlx::query(
        "select id, credential_revision, quota_observed_at, authentication_kind
             from provider_accounts
             where provider_kind = $1 and enabled and quota_observed_at is not null",
    )
    .bind(provider.as_str())
    .fetch_all(&repository.pool)
    .await
    .map_err(database_error)?;
    rows.iter()
        .filter_map(|row| {
            quota_version_from_row(row)
                .and_then(|version| {
                    let kind = get::<String>(row, "authentication_kind")?;
                    Ok(version.map(|v| (v, kind)))
                })
                .transpose()
        })
        .collect::<StoreResult<Vec<_>>>()
        .map_err(crate::core_store_error)
}

pub(in crate::postgres::provider_accounts) async fn versions(
    repository: &PgProviderAccountRepository,
    accounts: &[CoreProviderAccountId],
) -> Result<Vec<QuotaObservationVersion>, CoreStoreError> {
    let ids = accounts
        .iter()
        .map(CoreProviderAccountId::as_str)
        .collect::<Vec<_>>();
    let rows = sqlx::query("select id, credential_revision, quota_observed_at from provider_accounts where id = any($1) and quota_observed_at is not null")
        .bind(ids).fetch_all(&repository.pool).await.map_err(database_error)?;
    rows.iter()
        .filter_map(|row| super::super::quota_version_from_row(row).transpose())
        .collect::<crate::StoreResult<Vec<_>>>()
        .map_err(crate::core_store_error)
}

pub(in crate::postgres::provider_accounts) async fn accounts_used_since_quota(
    repository: &PgProviderAccountRepository,
    snapshots: &[QuotaObservationVersion],
) -> Result<Vec<CoreProviderAccountId>, CoreStoreError> {
    let (ids, times): (Vec<_>, Vec<_>) = snapshots
        .iter()
        .map(|s| (s.account_id.as_str(), DateTime::<Utc>::from(s.observed_at)))
        .unzip();
    // 按账号与完成时间探测共享索引，跨实例及重启复用已记录的请求事实
    let active: Vec<String> = sqlx::query_scalar(
        "select s.id from unnest($1::text[], $2::timestamptz[]) as s(id, observed_at)
             where exists (select 1 from request_analytics_facts r
                 where r.provider_account_ref = s.id and r.completed_at > s.observed_at
                 and r.outcome = 'succeeded' and r.operation = 'generate')",
    )
    .bind(ids)
    .bind(times)
    .fetch_all(&repository.pool)
    .await
    .map_err(database_error)?;
    active
        .into_iter()
        .map(|id| {
            CoreProviderAccountId::new(id)
                .map_err(|e| CoreStoreError::caused_by(CoreStoreErrorKind::InvalidData, e))
        })
        .collect()
}

pub(in crate::postgres::provider_accounts) async fn write(
    repository: &PgProviderAccountRepository,
    observation: QuotaObservation,
) -> Result<QuotaWriteOutcome, CoreStoreError> {
    let quota = JsonObject::try_from_value(
        "provider_quota_json",
        serde_json::Value::Object(observation.quota.clone().into_inner()),
        QUOTA_MAX_BYTES,
    )
    .map_err(crate::core_store_error)?;
    let revision =
        Revision::new(observation.expected_revision.get()).map_err(crate::core_store_error)?;
    let updated = if let Some(ref expected) = observation.expected_connection {
        if expected.account_id != observation.account_id
            || expected.credential_revision != observation.expected_revision
        {
            return Ok(QuotaWriteOutcome::Conflict);
        }
        let mut transaction = repository.pool.begin().await.map_err(database_error)?;
        // 先锁账号，再用新语句读取代理投影，避免等待行锁期间提交的变更使用旧语句快照
        sqlx::query("select id from provider_accounts where id = $1 for update")
            .bind(observation.account_id.as_str())
            .fetch_optional(&mut *transaction)
            .await
            .map_err(database_error)?;
        let row = sqlx::query(ACCOUNT_SELECT)
            .bind(observation.account_id.as_str())
            .fetch_optional(&mut *transaction)
            .await
            .map_err(database_error)?;
        let Some(row) = row else {
            return Ok(QuotaWriteOutcome::Conflict);
        };
        let account = core_account_from_summary(
            account_record_from_row(row)
                .map_err(crate::core_store_error)?
                .summary,
        )?;
        if !account.enabled() || UpstreamConnection::for_account(&account) != *expected {
            return Ok(QuotaWriteOutcome::Conflict);
        }
        let updated = super::super::repository::write_quota(
            &mut *transaction,
            observation.account_id.as_str(),
            revision,
            &observation,
            quota,
        )
        .await
        .map_err(crate::core_store_error)?;
        transaction.commit().await.map_err(database_error)?;
        updated
    } else {
        super::super::repository::write_quota(
            &repository.pool,
            observation.account_id.as_str(),
            revision,
            &observation,
            quota,
        )
        .await
        .map_err(crate::core_store_error)?
    };
    Ok(if updated {
        QuotaWriteOutcome::Updated
    } else {
        QuotaWriteOutcome::Conflict
    })
}

fn database_error(error: sqlx::Error) -> CoreStoreError {
    CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, error)
}
