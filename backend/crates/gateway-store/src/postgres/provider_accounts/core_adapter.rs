//! Core `ProviderAccountStore` 端口适配与 core 投影映射

use std::{collections::BTreeMap, time::SystemTime};

use super::*;
use crate::core_store_error;
use gateway_core::account::{CredentialBatch, SessionDataRevision};

const CREDENTIAL_READ_BATCH_SIZE: usize = 128;

impl PgProviderAccountRepository {
    // 冻结范围内选号时，不能先耗尽连接池等待时间，再为 SQL 行锁等待完整一轮
    async fn scheduling_accounts(
        &self,
        provider: &ProviderKind,
        account_ids: &[CoreProviderAccountId],
        omissions: Option<&gateway_core::account::AccountCatalogOmissions>,
    ) -> Result<Vec<CoreProviderAccount>, CoreStoreError> {
        self.scheduling_reads
            .run(
                self.pool.options().get_acquire_timeout(),
                self.list_core_accounts(Some(provider), false, Some(account_ids), omissions),
            )
            .await
            .map_err(|source| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, source))?
    }

    async fn list_core_accounts(
        &self,
        provider: Option<&ProviderKind>,
        include_disabled: bool,
        account_ids: Option<&[CoreProviderAccountId]>,
        omissions: Option<&gateway_core::account::AccountCatalogOmissions>,
    ) -> Result<Vec<CoreProviderAccount>, CoreStoreError> {
        if matches!(account_ids, Some([])) {
            return Ok(Vec::new());
        }
        let ids = account_ids.map(|ids| {
            ids.iter()
                .map(CoreProviderAccountId::as_str)
                .collect::<Vec<_>>()
        });
        self.list_provider_account_rows(
            if provider.is_some() {
                CORE_OUTBOUND_CANDIDATES
            } else {
                CORE_ACCOUNT_LIST
            },
            provider.map(ProviderKind::as_str),
            include_disabled,
            ids.as_deref(),
            omissions,
        )
        .await
        .map_err(core_store_error)?
        .into_iter()
        .map(|row| core_account_from_row(row).map_err(core_store_error))
        .collect()
    }

    async fn committed_credential_revision(
        &self,
        account_id: &str,
        next: i64,
    ) -> Result<CoreCredentialRevision, CoreStoreError> {
        let revision =
            Revision::new(to_u64(next).map_err(core_store_error)?).map_err(core_store_error)?;
        self.advance_protection_revision(account_id, revision).await;
        CoreCredentialRevision::new(revision.get())
            .map_err(|e| CoreStoreError::caused_by(CoreStoreErrorKind::InvalidData, e))
    }
}

#[async_trait]
impl ProviderAccountStore for PgProviderAccountRepository {
    fn outbound_policy(&self) -> gateway_core::account::AccountOutboundPolicy {
        self.outbound.clone()
    }

    async fn planned_weekly_resets(
        &self,
        accounts: &[CoreProviderAccountId],
    ) -> Result<BTreeMap<CoreProviderAccountId, SystemTime>, CoreStoreError> {
        self.load_planned_weekly_resets(accounts).await
    }

    async fn list_for_bucket_warmup(
        &self,
        provider: &ProviderKind,
    ) -> Result<Vec<CoreProviderAccount>, CoreStoreError> {
        let ids = self
            .bucket_warmup_accounts(provider)
            .await
            .map_err(core_store_error)?;
        self.list_core_accounts(Some(provider), false, Some(&ids), None)
            .await
    }

    async fn models_used_since(
        &self,
        account: &CoreProviderAccountId,
        models: &[String],
        since: SystemTime,
    ) -> Result<bool, CoreStoreError> {
        self.has_model_generation(account, models, since)
            .await
            .map_err(core_store_error)
    }

    async fn load_quota_warmup_state(
        &self,
        account: &CoreProviderAccount,
    ) -> Result<Option<gateway_core::account::QuotaWarmupState>, CoreStoreError> {
        self.load_warmup_state(account)
            .await
            .map_err(core_store_error)
    }

    async fn compare_and_swap_quota_warmup_state(
        &self,
        update: gateway_core::account::QuotaWarmupStateUpdate<'_>,
    ) -> Result<bool, CoreStoreError> {
        self.write_warmup_state(update)
            .await
            .map_err(core_store_error)
    }

    async fn load_account_catalogs(
        &self,
        provider: &ProviderKind,
    ) -> Result<Vec<gateway_core::account::StoredAccountCatalog>, CoreStoreError> {
        self.load_model_catalogs(provider).await
    }

    async fn load_local_catalog(
        &self,
        account: &CoreProviderAccount,
    ) -> Result<Option<gateway_core::account::LocalAccountCatalog>, CoreStoreError> {
        self.load_model_catalog(account).await
    }

    async fn save_account_catalog(
        &self,
        observation: &gateway_core::account::AccountCatalogObservation,
        document: &[u8],
    ) -> Result<bool, CoreStoreError> {
        self.save_model_catalog(observation, document).await
    }

    async fn create_account(&self, account: CoreNewProviderAccount) -> Result<(), CoreStoreError> {
        if account.account.revision().get() != 1 {
            return Err(CoreStoreError::new(CoreStoreErrorKind::InvalidData));
        }
        let credential = JsonObject::try_from_value(
            "provider_credentials_json",
            serde_json::Value::Object(account.credential.into_inner()),
            CREDENTIALS_MAX_BYTES,
        )
        .map_err(core_store_error)?;
        self.insert_provider_account(NewProviderAccount {
            preserve_catalog_etag: None,
            outbound_proxy: account.account.outbound_proxy().cloned(),
            id: account.account.id().as_str().to_owned(),
            provider_kind: account.account.provider().as_str().to_owned(),
            name: account.account.name().to_owned(),
            email: account.account.email().map(str::to_owned),
            upstream_user_id: account.account.upstream_user_id().map(str::to_owned),
            upstream_account_id: account.account.upstream_account_id().map(str::to_owned),
            plan_type: account.account.plan_type().map(str::to_owned),
            authentication_kind: account.account.authentication_kind().to_owned(),
            provider_credentials_json: credential,
            has_refresh_token: account.account.has_refresh_token(),
            access_token_expires_at: account
                .account
                .access_token_expires_at()
                .map(DateTime::<Utc>::from),
            next_refresh_at: account.account.next_refresh_at().map(DateTime::<Utc>::from),
            enabled: account.account.enabled(),
            concurrency_limit: account.account.concurrency_limit(),
            rpm_limit: account.account.rpm_limit(),
            weight: account.account.weight(),
            model_access: Some(
                account
                    .model_access
                    .unwrap_or_else(|| account.account.model_access().clone()),
            ),
            credential_state: account.account.credential_state(),
            credential_observed_at: Utc::now(),
        })
        .await
        .map_err(core_store_error)
    }

    async fn get_account(
        &self,
        account: &CoreProviderAccountId,
    ) -> Result<Option<CoreProviderAccount>, CoreStoreError> {
        repository::load_core_account(&self.pool, account.as_str())
            .await
            .map_err(core_store_error)
    }

    async fn get_accounts(
        &self,
        accounts: &[CoreProviderAccountId],
    ) -> Result<Vec<CoreProviderAccount>, CoreStoreError> {
        self.list_core_accounts(None, true, Some(accounts), None)
            .await
    }

    async fn list_accounts(&self) -> Result<Vec<CoreProviderAccount>, CoreStoreError> {
        self.list_core_accounts(None, true, None, None).await
    }

    async fn list_for_provider(
        &self,
        provider: &ProviderKind,
        include_disabled: bool,
    ) -> Result<Vec<CoreProviderAccount>, CoreStoreError> {
        self.list_core_accounts(Some(provider), include_disabled, None, None)
            .await
    }

    async fn list_catalog_candidates(
        &self,
        provider: &ProviderKind,
        accounts: &[CoreProviderAccountId],
        omissions: &gateway_core::account::AccountCatalogOmissions,
    ) -> Result<Vec<CoreProviderAccount>, CoreStoreError> {
        self.scheduling_accounts(provider, accounts, Some(omissions))
            .await
    }

    async fn list_for_provider_accounts(
        &self,
        provider: &ProviderKind,
        account_ids: &[CoreProviderAccountId],
    ) -> Result<Vec<CoreProviderAccount>, CoreStoreError> {
        self.scheduling_accounts(provider, account_ids, None).await
    }

    async fn list_refresh_candidates(
        &self,
        query: CoreProviderRefreshQuery,
    ) -> Result<Vec<LoadedCredential>, CoreStoreError> {
        let rows = sqlx::query(REFRESH_CANDIDATES_SELECT)
            .bind(query.provider().as_str())
            .bind(DateTime::<Utc>::from(query.refresh_due_before()))
            .bind(DateTime::<Utc>::from(query.force_due_before()))
            .bind(DateTime::<Utc>::from(query.observed_at()))
            .bind(i64::from(query.limit().get()))
            .fetch_all(&self.pool)
            .await
            .map_err(|source| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, source))?;
        rows.into_iter()
            .map(|row| loaded_credential_from_row(row).map_err(core_store_error))
            .collect()
    }

    async fn load_credential(
        &self,
        account: &CoreProviderAccountId,
        expected_revision: CoreCredentialRevision,
    ) -> Result<LoadedCredential, CoreStoreError> {
        let loaded = self.load_current_credential(account).await?;
        if loaded.account.revision().get() != expected_revision.get() {
            return Err(CoreStoreError::new(CoreStoreErrorKind::Conflict));
        }
        Ok(loaded)
    }

    async fn load_credentials(
        &self,
        provider: &ProviderKind,
        accounts: &[(&CoreProviderAccountId, CoreCredentialRevision)],
    ) -> Result<CredentialBatch, CoreStoreError> {
        let mut result = CredentialBatch {
            loaded: Vec::with_capacity(accounts.len()),
            first_error: None,
        };
        for batch in accounts.chunks(CREDENTIAL_READ_BATCH_SIZE) {
            let ids = batch.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>();
            let mut rows = sqlx::query(CORE_CREDENTIALS_BY_IDS)
                .bind(ids)
                .bind(provider.as_str())
                .fetch_all(&self.pool)
                .await
                .map_err(|source| {
                    CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, source)
                })?
                .into_iter();
            // 按输入顺序核对身份，缺项时不能把下一行当作当前账号的凭据
            let read = batch.iter().try_for_each(|&(id, revision)| {
                let row = rows
                    .next()
                    .ok_or_else(|| CoreStoreError::new(CoreStoreErrorKind::InvalidData))?;
                let credential = loaded_credential_from_row(row).map_err(core_store_error)?;
                if credential.account.id() != id {
                    return Err(CoreStoreError::new(CoreStoreErrorKind::InvalidData));
                }
                if credential.account.revision() != revision {
                    return Err(CoreStoreError::new(CoreStoreErrorKind::Conflict));
                }
                result.loaded.push(credential);
                Ok(())
            });
            if let Err(error) = read {
                result.first_error = Some(error);
                break;
            }
        }
        Ok(result)
    }

    async fn load_current_credential(
        &self,
        account: &CoreProviderAccountId,
    ) -> Result<LoadedCredential, CoreStoreError> {
        let row = repository::load_account_row(&self.pool, CORE_CREDENTIAL_BY_ID, account.as_str())
            .await
            .map_err(core_store_error)?
            .ok_or_else(|| CoreStoreError::new(CoreStoreErrorKind::InvalidData))?;
        loaded_credential_from_row(row).map_err(core_store_error)
    }

    async fn compare_and_swap_credential(
        &self,
        update: CredentialCasUpdate,
    ) -> Result<CredentialCasOutcome, CoreStoreError> {
        let CredentialCasUpdateParts {
            account_id,
            expected_revision,
            profile,
            preserve_profile,
            preserve_catalog_etag,
            preserve_access_token_expiry,
            credential,
            has_refresh_token,
            access_token_expires_at,
            next_refresh_at,
            account_state,
        } = update.into_parts();
        if profile.account_id != account_id {
            return Err(CoreStoreError::new(CoreStoreErrorKind::InvalidData));
        }
        let account_id = account_id.as_str().to_owned();
        let credentials = JsonObject::try_from_value(
            "provider_credentials_json",
            serde_json::Value::Object(credential.into_inner()),
            CREDENTIALS_MAX_BYTES,
        )
        .map_err(core_store_error)?;
        let credential_state = account_state
            .as_ref()
            .map(|state| state.credential_state.as_str());
        let credential_observed_at = account_state
            .as_ref()
            .map(|state| DateTime::<Utc>::from(state.observed_at));
        let error_reason = account_state
            .as_ref()
            .and_then(|state| state.error_reason.map(AccountErrorReason::as_str));
        let message = account_state
            .as_ref()
            .and_then(|state| state.message.as_deref());
        let previous = to_i64(expected_revision.get()).map_err(core_store_error)?;
        let update = sqlx::query_scalar::<_, i64>(
            "update builtin_provider_accounts
             set name = case when $14 then name else $3 end,
                 email = case when $14 then email else $4 end,
                 plan_type = case when $14 then plan_type else $5 end,
                 quota_warmup_state = case when $14 then quota_warmup_state else '{}'::jsonb end, quota_warmup_revision = quota_warmup_revision + 1, provider_quota_json = case when $14 then provider_quota_json else null end, quota_paused = case when $14 then quota_paused else false end,
                 quota_observed_at = case when $14 then quota_observed_at else null end,
                 quota_group_limited_until = case when $14 then quota_group_limited_until else null end,
                 provider_credentials_json = $6,
                 credential_revision = credential_revision + 1,
                 has_refresh_token = $7,
                 access_token_expires_at = case when $15 then access_token_expires_at else $8 end,
                 next_refresh_at = $9,
                 credential_state = case
                   when $10::text is not null
                   then $10 else credential_state end,
                 credential_observed_at = case
                   when $10::text is not null
                   then $11 else credential_observed_at end,
                 last_error_reason = case
                   when $10::text is not null
                   then $12 else last_error_reason end,
                 last_error_message = case
                   when $10::text is not null
                   then $13 else last_error_message end,
                 updated_at = greatest(now(), updated_at, $11)
             where id = $1 and credential_revision = $2
             returning credential_revision",
        )
        .bind(&account_id)
        .bind(previous)
        .bind(profile.name)
        .bind(profile.email)
        .bind(profile.plan_type)
        .bind(credentials.as_value())
        .bind(has_refresh_token)
        .bind(access_token_expires_at.map(DateTime::<Utc>::from))
        .bind(next_refresh_at.map(DateTime::<Utc>::from))
        .bind(credential_state)
        .bind(credential_observed_at)
        .bind(error_reason)
        .bind(message)
        .bind(preserve_profile)
        .bind(preserve_access_token_expiry);
        let unavailable = |e| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, e);
        let next = if let Some(etag) = preserve_catalog_etag {
            let mut tx = self.pool.begin().await.map_err(unavailable)?;
            let next = update.fetch_optional(&mut *tx).await.map_err(unavailable)?;
            if let Some(next) = next {
                Self::carry_model_catalog(&mut tx, &account_id, previous, next, &etag)
                    .await
                    .map_err(unavailable)?;
            }
            tx.commit().await.map_err(unavailable)?;
            next
        } else {
            update
                .fetch_optional(&self.pool)
                .await
                .map_err(unavailable)?
        };
        match next {
            Some(next) => Ok(CredentialCasOutcome::Updated(
                self.committed_credential_revision(&account_id, next)
                    .await?,
            )),
            None => Ok(CredentialCasOutcome::Conflict),
        }
    }

    async fn compare_and_swap_session_data(
        &self,
        account: &CoreProviderAccount,
        credential: PlaintextCredential,
    ) -> Result<Option<SessionDataRevision>, CoreStoreError> {
        let credential = JsonObject::try_from_value(
            "provider_credentials_json",
            serde_json::Value::Object(credential.into_inner()),
            CREDENTIALS_MAX_BYTES,
        )
        .map_err(core_store_error)?;
        let previous = to_i64(account.revision().get()).map_err(core_store_error)?;
        let unavailable = |e| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, e);
        let mut tx = self.pool.begin().await.map_err(unavailable)?;
        let changed: Option<(i64, bool)> = sqlx::query_as(
            "update builtin_provider_accounts set provider_credentials_json=$3,
                 credential_revision=credential_revision+1, quota_warmup_revision=quota_warmup_revision+1,
                 updated_at=greatest(now(),updated_at)
             where id=$1 and credential_revision=$2
             returning credential_revision, plan_type is not distinct from $4",
        ).bind(account.id().as_str()).bind(previous).bind(credential.as_value()).bind(account.plan_type())
            .fetch_optional(&mut *tx).await.map_err(unavailable)?;
        let Some((next, same_plan)) = changed else {
            tx.rollback().await.map_err(unavailable)?;
            return Ok(None);
        };
        if same_plan {
            // 先锁账号，再读取可能在等锁期间提交的目录，不重写正文、观测时间或 ETag
            sqlx::query("update provider_account_model_catalogs set credential_revision=$3
                where account_id=$1 and credential_revision=$2 and plan_type is not distinct from $4")
                .bind(account.id().as_str()).bind(previous).bind(next).bind(account.plan_type()).execute(&mut *tx).await.map_err(unavailable)?;
        }
        tx.commit().await.map_err(unavailable)?;
        Ok(Some(SessionDataRevision {
            revision: self
                .committed_credential_revision(account.id().as_str(), next)
                .await?,
            same_plan,
        }))
    }

    async fn get_quotas(
        &self,
        accounts: &[CoreProviderAccountId],
    ) -> Result<Vec<QuotaObservation>, CoreStoreError> {
        if accounts.is_empty() {
            return Ok(Vec::new());
        }
        let account_ids = accounts
            .iter()
            .map(CoreProviderAccountId::as_str)
            .collect::<Vec<_>>();
        let rows = sqlx::query(
            "select id, credential_revision, plan_type, provider_quota_json, quota_observed_at, \
                    quota_access_state, quota_evidence, quota_access_observed_at, quota_reset_at, quota_exhaustion_deadline, quota_group_limited_until, quota_limit_window_minutes \
             from builtin_provider_accounts \
             where id = any($1) and quota_observed_at is not null",
        )
        .bind(account_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(|source| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, source))?;
        rows.into_iter()
            .map(|row| {
                let account_id = row.try_get::<String, _>("id").map_err(|source| {
                    CoreStoreError::caused_by(CoreStoreErrorKind::InvalidData, source)
                })?;
                let revision = row
                    .try_get::<i64, _>("credential_revision")
                    .ok()
                    .and_then(|value| u64::try_from(value).ok())
                    .and_then(|value| CoreCredentialRevision::new(value).ok())
                    .ok_or_else(|| CoreStoreError::new(CoreStoreErrorKind::InvalidData))?;
                let quota = match row
                    .try_get::<Option<serde_json::Value>, _>("provider_quota_json")
                    .map_err(|source| {
                        CoreStoreError::caused_by(CoreStoreErrorKind::InvalidData, source)
                    })? {
                    Some(serde_json::Value::Object(fields)) => fields,
                    _ => serde_json::Map::new(),
                };
                let observed_at = row
                    .try_get::<DateTime<Utc>, _>("quota_observed_at")
                    .map_err(|source| {
                        CoreStoreError::caused_by(CoreStoreErrorKind::InvalidData, source)
                    })?;
                let state = rows::quota_state_from_row(&row).map_err(core_store_error)?;
                Ok(QuotaObservation {
                    merge_base: None,
                    quota_pause: None,
                    expected_connection: None,
                    plan_type: row.try_get("plan_type").map_err(|source| {
                        CoreStoreError::caused_by(CoreStoreErrorKind::InvalidData, source)
                    })?,
                    account_id: CoreProviderAccountId::new(account_id).map_err(|source| {
                        CoreStoreError::caused_by(CoreStoreErrorKind::InvalidData, source)
                    })?,
                    expected_revision: revision,
                    quota: OpaqueProviderData::new(quota),
                    observed_at: observed_at.into(),
                    state,
                })
            })
            .collect()
    }

    async fn compare_and_swap_quota(
        &self,
        observation: QuotaObservation,
    ) -> Result<QuotaWriteOutcome, CoreStoreError> {
        super::quota::write(self, observation).await
    }

    async fn list_quota_versions(
        &self,
        provider: &ProviderKind,
    ) -> Result<Vec<(gateway_core::account::QuotaObservationVersion, String)>, CoreStoreError> {
        super::quota::provider_versions(self, provider).await
    }

    async fn get_quota_versions(
        &self,
        accounts: &[CoreProviderAccountId],
    ) -> Result<Vec<gateway_core::account::QuotaObservationVersion>, CoreStoreError> {
        super::quota::versions(self, accounts).await
    }

    async fn accounts_used_since_quota(
        &self,
        snapshots: &[gateway_core::account::QuotaObservationVersion],
    ) -> Result<Vec<CoreProviderAccountId>, CoreStoreError> {
        super::quota::accounts_used_since_quota(self, snapshots).await
    }

    async fn apply_quota_access(
        &self,
        change: QuotaAccessChange,
    ) -> Result<QuotaWriteOutcome, CoreStoreError> {
        let updated = self
            .apply_provider_quota_access(
                change.account_id.as_str(),
                Revision::new(change.expected_revision.get()).map_err(core_store_error)?,
                change.state,
            )
            .await
            .map_err(core_store_error)?;
        Ok(if updated {
            QuotaWriteOutcome::Updated
        } else {
            QuotaWriteOutcome::Conflict
        })
    }

    async fn touch_quota_observation(
        &self,
        touch: QuotaObservationTouch,
    ) -> Result<QuotaWriteOutcome, CoreStoreError> {
        let updated = self
            .touch_provider_quota_observation(
                touch.account_id.as_str(),
                Revision::new(touch.expected_revision.get()).map_err(core_store_error)?,
                DateTime::<Utc>::from(touch.observed_at),
            )
            .await
            .map_err(core_store_error)?;
        Ok(if updated {
            QuotaWriteOutcome::Updated
        } else {
            QuotaWriteOutcome::Conflict
        })
    }

    async fn expire_access_token(
        &self,
        account: &CoreProviderAccount,
        observed_at: std::time::SystemTime,
    ) -> Result<bool, CoreStoreError> {
        let result = sqlx::query(
            "update builtin_provider_accounts
             set access_token_expires_at = least(access_token_expires_at, $3),
                 updated_at = greatest(now(), updated_at, $3)
             where id = $1 and credential_revision = $2
               and (credential_observed_at is null or credential_observed_at <= $3)",
        )
        .bind(account.id().as_str())
        .bind(to_i64(account.revision().get()).map_err(core_store_error)?)
        .bind(DateTime::<Utc>::from(observed_at))
        .execute(&self.pool)
        .await
        .map_err(|source| CoreStoreError::caused_by(CoreStoreErrorKind::Unavailable, source))?;
        Ok(result.rows_affected() == 1)
    }

    async fn apply_state_change(&self, change: AccountStateChange) -> Result<(), CoreStoreError> {
        let updated = self
            .apply_provider_account_state(ProviderAccountStateUpdate {
                account_id: change.account_id.as_str().to_owned(),
                expected_revision: Revision::new(change.expected_revision.get())
                    .map_err(core_store_error)?,
                credential_state: change.credential_state,
                credential_observed_at: DateTime::<Utc>::from(change.observed_at),
                error_reason: change.error_reason,
                message: change.message,
            })
            .await
            .map_err(core_store_error)?;
        if updated {
            Ok(())
        } else {
            Err(CoreStoreError::new(CoreStoreErrorKind::Conflict))
        }
    }

    async fn update_account(
        &self,
        update: CoreProviderAccountUpdate,
    ) -> Result<(), CoreStoreError> {
        let updated = self
            .update_provider_account(UpdateProviderAccount {
                id: update.account_id.as_str().to_owned(),
                name: update.name,
                email: update.email,
                plan_type: update.plan_type,
            })
            .await
            .map_err(core_store_error)?;
        require_core_update(updated)
    }

    async fn set_enabled(
        &self,
        account: &CoreProviderAccountId,
        enabled: bool,
    ) -> Result<(), CoreStoreError> {
        let updated = self
            .set_provider_account_enabled(account.as_str(), enabled)
            .await
            .map_err(core_store_error)?;
        require_core_update(updated)
    }

    async fn delete_account(&self, account: &CoreProviderAccountId) -> Result<(), CoreStoreError> {
        let deleted = self
            .delete_provider_account(account.as_str())
            .await
            .map_err(core_store_error)?;
        require_core_update(deleted)
    }
}
