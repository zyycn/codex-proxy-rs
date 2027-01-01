//! 账号目录的版本约束写入和按相同正文合并的批量恢复

use super::{
    CoreCredentialRevision, CoreProviderAccountId, CoreStoreError, CoreStoreErrorKind, DateTime,
    PgProviderAccountRepository, ProviderKind, Utc,
};
use gateway_core::account::{AccountCatalogObservation, StoredAccountCatalog};

impl PgProviderAccountRepository {
    pub(super) async fn carry_model_catalog(
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        account_id: &str,
        previous_revision: i64,
        revision: i64,
        etag: &str,
    ) -> Result<bool, sqlx::Error> {
        // 取得账号 CAS 行锁后用新语句读目录，覆盖刚刚在锁前提交的首次观测
        let result = sqlx::query(
            "update provider_account_model_catalogs c set credential_revision = a.credential_revision
             from builtin_provider_accounts a where a.id = $1 and c.account_id = a.id
               and c.credential_revision = $2 and a.credential_revision = $3
               and c.etag = $4 and c.plan_type is not distinct from a.plan_type",
        )
        .bind(account_id)
        .bind(previous_revision)
        .bind(revision)
        .bind(etag)
        .execute(&mut **transaction)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub(super) async fn load_model_catalogs(
        &self,
        provider: &ProviderKind,
    ) -> Result<Vec<StoredAccountCatalog>, CoreStoreError> {
        // 先聚合轻量归属，再按主键读取代表正文，避免一万个相同账号展开一万份 TOAST
        let rows = sqlx::query_as::<_, (Vec<String>, Vec<i64>, Vec<Option<String>>, Vec<Option<String>>, Vec<DateTime<Utc>>, Vec<u8>)>(
            "select g.ids, g.revisions, g.plans, g.etags, g.times, d.document from (
               select min(c.account_id) representative, array_agg(c.account_id order by c.account_id) ids,
                 array_agg(c.credential_revision order by c.account_id) revisions,
                 array_agg(c.plan_type order by c.account_id) plans, array_agg(c.etag order by c.account_id) etags, array_agg(c.observed_at order by c.account_id) times
               from provider_account_model_catalogs c join builtin_provider_accounts a on a.id=c.account_id
               left join account_outbound_proxies p on p.id=a.outbound_proxy_id
               where a.provider_kind=$1 and a.enabled and p.requests_blocked is not true and a.credential_state in ('unknown','ready')
                 and (a.access_token_expires_at is null or a.access_token_expires_at > now())
                 and a.credential_revision=c.credential_revision and a.plan_type is not distinct from c.plan_type
               group by c.document_hash
             ) g join provider_account_model_catalogs d on d.account_id=g.representative")
            .bind(provider.as_str()).fetch_all(&self.pool).await.map_err(unavailable)?;
        rows.into_iter()
            .map(|(ids, revisions, plans, etags, times, document)| {
                let accounts = ids
                    .into_iter()
                    .zip(revisions)
                    .zip(plans)
                    .zip(etags)
                    .zip(times)
                    .map(|((((id, revision), plan), etag), time)| {
                        Ok(AccountCatalogObservation {
                            account_id: CoreProviderAccountId::new(id).map_err(|e| {
                                CoreStoreError::caused_by(CoreStoreErrorKind::InvalidData, e)
                            })?,
                            revision: CoreCredentialRevision::new(
                                u64::try_from(revision).map_err(|_| {
                                    CoreStoreError::new(CoreStoreErrorKind::InvalidData)
                                })?,
                            )
                            .map_err(|e| {
                                CoreStoreError::caused_by(CoreStoreErrorKind::InvalidData, e)
                            })?,
                            plan,
                            etag,
                            observed_at: time.into(),
                        })
                    })
                    .collect::<Result<_, CoreStoreError>>()?;
                Ok(StoredAccountCatalog {
                    accounts,
                    document: document.into(),
                })
            })
            .collect()
    }

    pub(super) async fn load_model_catalog(
        &self,
        account: &gateway_core::account::ProviderAccount,
    ) -> Result<Option<gateway_core::account::LocalAccountCatalog>, CoreStoreError> {
        let revision = i64::try_from(account.revision().get())
            .map_err(|_| CoreStoreError::new(CoreStoreErrorKind::InvalidData))?;
        let row = sqlx::query_as::<_, (Option<String>, DateTime<Utc>, Vec<u8>)>(
            "select c.etag, c.observed_at, c.document
             from provider_account_model_catalogs c join builtin_provider_accounts a on a.id=c.account_id
             where a.id=$1 and a.provider_kind=$2 and a.credential_revision=$3 and a.plan_type is not distinct from $4
               and c.credential_revision=a.credential_revision and c.plan_type is not distinct from a.plan_type",
        )
        .bind(account.id().as_str())
        .bind(account.provider().as_str())
        .bind(revision)
        .bind(account.plan_type())
        .fetch_optional(&self.pool).await.map_err(unavailable)?;
        Ok(row.map(|(etag, observed_at, document)| {
            let observation = AccountCatalogObservation {
                account_id: account.id().clone(),
                revision: account.revision(),
                plan: account.plan_type().map(str::to_owned),
                etag,
                observed_at: observed_at.into(),
            };
            (observation, document.into())
        }))
    }

    pub(super) async fn save_model_catalog(
        &self,
        observation: &AccountCatalogObservation,
        document: &[u8],
    ) -> Result<bool, CoreStoreError> {
        // 相同正文复用旧 TOAST 值，定期复查只更新账号观测，减少正文重写及 WAL
        let result = sqlx::query("insert into provider_account_model_catalogs (account_id, credential_revision, plan_type, observed_at, document, etag)
            select a.id, a.credential_revision, a.plan_type, $4, $5, $6 from builtin_provider_accounts a
            where a.id=$1 and a.credential_revision=$2 and a.plan_type is not distinct from $3 for share
            on conflict (account_id) do update set credential_revision=excluded.credential_revision, plan_type=excluded.plan_type,
            etag=excluded.etag, observed_at=excluded.observed_at, document=case
                when provider_account_model_catalogs.document_hash=excluded.document_hash
                then provider_account_model_catalogs.document else excluded.document end
            where provider_account_model_catalogs.credential_revision < excluded.credential_revision or
            (provider_account_model_catalogs.credential_revision=excluded.credential_revision and provider_account_model_catalogs.observed_at <= excluded.observed_at)")
            .bind(observation.account_id.as_str()).bind(i64::try_from(observation.revision.get()).map_err(|_|CoreStoreError::new(CoreStoreErrorKind::InvalidData))?)
            .bind(observation.plan.as_deref()).bind(DateTime::<Utc>::from(observation.observed_at)).bind(document).bind(observation.etag.as_deref())
            .execute(&self.pool).await.map_err(unavailable)?;
        Ok(result.rows_affected() == 1)
    }
}

fn unavailable(source: sqlx::Error) -> CoreStoreError {
    CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, source)
}
