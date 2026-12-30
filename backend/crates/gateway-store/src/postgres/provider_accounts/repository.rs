//! Pg 账号 repository：Core/Admin 端口实现与 admin 事务

use super::*;

#[async_trait]
pub trait ProviderAccountRepository: Send + Sync {
    async fn load_provider_account(&self, id: &str) -> StoreResult<Option<ProviderAccountRecord>>;
    async fn list_plugin_accounts(
        &self,
        provider_kind: Option<&str>,
        cursor: Option<&str>,
        limit: i64,
    ) -> StoreResult<Vec<ProviderAccountSummary>>;
    async fn list_provider_accounts(
        &self,
        provider_kind: Option<&str>,
        include_disabled: bool,
    ) -> StoreResult<Vec<ProviderAccountSummary>>;
    async fn insert_provider_account(&self, account: NewProviderAccount) -> StoreResult<()>;
    async fn update_provider_account(&self, account: UpdateProviderAccount) -> StoreResult<bool>;
    async fn compare_and_swap_credentials(
        &self,
        update: ProviderCredentialUpdate,
    ) -> StoreResult<Revision>;
    async fn apply_provider_account_state(
        &self,
        update: ProviderAccountStateUpdate,
    ) -> StoreResult<bool>;
    async fn set_provider_account_enabled(&self, id: &str, enabled: bool) -> StoreResult<bool>;
    async fn touch_provider_quota_observation(
        &self,
        account_id: &str,
        expected_revision: Revision,
        observed_at: DateTime<Utc>,
    ) -> StoreResult<bool>;
    async fn apply_provider_quota_access(
        &self,
        account_id: &str,
        expected_revision: Revision,
        state: QuotaState,
    ) -> StoreResult<bool>;
    async fn delete_provider_account(&self, id: &str) -> StoreResult<bool>;
}

#[async_trait]
pub trait ProviderAccountAdminRepository: Send + Sync {
    async fn export_provider_accounts(
        &self,
        scope: ProviderAccountAdminScope,
        account_ids: Vec<String>,
    ) -> StoreResult<Vec<ProviderAccountRecord>>;

    async fn import_provider_accounts(
        &self,
        command: ImportProviderAccounts,
    ) -> StoreResult<ProviderAccountAdminImport>;

    async fn rotate_provider_account(
        &self,
        command: RotateProviderAccount,
    ) -> StoreResult<ProviderAccountAdminRotation>;

    async fn batch_update_provider_accounts_admin(
        &self,
        command: BatchUpdateProviderAccountsAdmin,
    ) -> StoreResult<Revision>;

    async fn recover_provider_account_admin(
        &self,
        command: RecoverProviderAccount,
    ) -> StoreResult<Revision>;

    async fn delete_provider_accounts_admin(
        &self,
        command: DeleteProviderAccounts,
    ) -> StoreResult<Revision>;
}

#[derive(Clone)]
pub struct PgProviderAccountRepository {
    pub(super) scheduling_reads: std::sync::Arc<crate::postgres::admission_reads::AdmissionReads>,
    pub(crate) pool: PgPool,
    protection: Option<std::sync::Arc<dyn gateway_core::provider_ports::ProviderCooldownPort>>,
}

impl PgProviderAccountRepository {
    pub(super) async fn import_with_task(
        &self,
        command: ImportProviderAccounts,
        task: Option<gateway_admin::model::import_tasks::ImportTaskClaim>,
    ) -> StoreResult<ProviderAccountAdminImport> {
        let mut transaction = self.pool.begin().await.map_err(|source| {
            postgres_unavailable("begin provider account admin import", source)
        })?;
        let result = async {
            let imported =
                import_provider_accounts_in_transaction(&mut transaction, command).await?;
            if let Some(claim) = task {
                crate::postgres::import_tasks::commit_item(
                    &mut transaction,
                    &claim,
                    &imported.account_ids,
                )
                .await?;
            }
            Ok(imported)
        }
        .await;
        let imported =
            finish_admin_transaction(transaction, result, "provider account admin import").await?;
        use futures::{StreamExt as _, stream};
        stream::iter(&imported.credential_revisions)
            .for_each_concurrent(32, |(account, revision)| {
                self.advance_protection_revision(account, *revision)
            })
            .await;
        Ok(imported)
    }

    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            scheduling_reads: Default::default(),
            pool,
            protection: None,
        }
    }
    #[must_use]
    pub fn with_account_error_protection(
        mut self,
        protection: std::sync::Arc<dyn gateway_core::provider_ports::ProviderCooldownPort>,
    ) -> Self {
        self.protection = Some(protection);
        self
    }

    pub(super) async fn load_scoped_records(
        executor: impl sqlx::PgExecutor<'_>,
        provider_kind: &str,
        ids: &[String],
        authentication_kinds: Option<&[&str]>,
    ) -> StoreResult<Vec<ProviderAccountRecord>> {
        let rows = sqlx::query(ACCOUNT_SELECT_BY_IDS)
            .bind(ids)
            .bind(provider_kind)
            .bind(authentication_kinds)
            .fetch_all(executor)
            .await
            .map_err(|source| postgres_unavailable("load scoped provider accounts", source))?;
        rows.into_iter().map(account_record_from_row).collect()
    }

    pub(super) async fn list_provider_account_rows(
        &self,
        select: &'static str,
        provider_kind: Option<&str>,
        include_disabled: bool,
        account_ids: Option<&[&str]>,
        omissions: Option<&gateway_core::account::AccountCatalogOmissions>,
    ) -> StoreResult<Vec<sqlx::postgres::PgRow>> {
        let mut query = sqlx::QueryBuilder::<Postgres>::new(select);
        if let Some(provider_kind) = provider_kind {
            query
                .push(" and a.provider_kind = ")
                .push_bind(provider_kind);
        }
        if !include_disabled {
            query.push(" and a.enabled");
        }
        if let Some(account_ids) = account_ids {
            query
                .push(" and a.id = any(")
                .push_bind(account_ids)
                .push("::text[])");
        }
        if let Some(omit) = omissions {
            let hashes = omit
                .documents
                .iter()
                .map(<[u8; 32]>::as_slice)
                .collect::<Vec<_>>();
            let exceptions = omit
                .exceptions
                .iter()
                .map(|id| id.as_str())
                .collect::<Vec<_>>();
            query
                .push(
                    " and not exists (select 1 from provider_account_model_catalogs c
                where c.account_id=a.id and c.credential_revision=a.credential_revision
                and c.plan_type is not distinct from a.plan_type and c.document_hash=any(",
                )
                .push_bind(hashes)
                .push("::bytea[]) and c.observed_at <= ")
                .push_bind(DateTime::<Utc>::from(omit.as_of))
                .push(" and not (c.account_id=any(")
                .push_bind(exceptions)
                .push("::text[])))");
        }
        query.push(" order by a.provider_kind, a.name, a.id");
        let mut connection = crate::timing::observe("pg_accounts_acquire", self.pool.acquire())
            .await
            .map_err(|source| {
                postgres_unavailable("acquire provider account connection", source)
            })?;
        crate::timing::observe(
            "pg_accounts_query",
            query.build().fetch_all(&mut *connection),
        )
        .await
        .map_err(|source| postgres_unavailable("list provider accounts", source))
    }

    /// PostgreSQL 已提交的凭据结果不能因可丢失运行态失败而回报未提交
    pub(super) async fn advance_protection_revision(&self, account: &str, revision: Revision) {
        let Some(protection) = &self.protection else {
            return;
        };
        let (Ok(account), Ok(revision)) = (
            CoreProviderAccountId::new(account),
            CoreCredentialRevision::new(revision.get()),
        ) else {
            return;
        };
        if !matches!(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                protection.advance_protection_revision(&account, revision)
            )
            .await,
            Ok(Ok(_))
        ) {
            tracing::warn!("credential committed but account protection revision was not advanced");
        }
    }
}

pub(super) async fn load_account_row<'e>(
    executor: impl sqlx::Executor<'e, Database = Postgres>,
    select: &'static str,
    id: &str,
) -> StoreResult<Option<sqlx::postgres::PgRow>> {
    require_nonempty(ENTITY, "id", id)?;
    sqlx::query(select)
        .bind(id)
        .fetch_optional(executor)
        .await
        .map_err(|source| postgres_unavailable("load provider account", source))
}

pub(super) async fn load_account_summary<'e>(
    executor: impl sqlx::Executor<'e, Database = Postgres>,
    id: &str,
) -> StoreResult<Option<ProviderAccountSummary>> {
    load_account_row(executor, ACCOUNT_SUMMARY_BY_ID, id)
        .await?
        .map(account_summary_from_row)
        .transpose()
}

pub(super) async fn load_core_account<'e>(
    executor: impl sqlx::Executor<'e, Database = Postgres>,
    id: &str,
) -> StoreResult<Option<CoreProviderAccount>> {
    load_account_row(executor, CORE_ACCOUNT_BY_ID, id)
        .await?
        .map(core_account_from_row)
        .transpose()
}

#[async_trait]
impl ProviderAccountRepository for PgProviderAccountRepository {
    async fn load_provider_account(&self, id: &str) -> StoreResult<Option<ProviderAccountRecord>> {
        load_account_row(&self.pool, ACCOUNT_SELECT, id)
            .await?
            .map(account_record_from_row)
            .transpose()
    }

    async fn list_plugin_accounts(
        &self,
        provider_kind: Option<&str>,
        cursor: Option<&str>,
        limit: i64,
    ) -> StoreResult<Vec<ProviderAccountSummary>> {
        if provider_kind.is_some_and(str::is_empty) {
            return Err(invalid("account provider kind must not be empty"));
        }
        if limit <= 0 {
            return Err(invalid("plugin account page limit must be positive"));
        }
        let rows = sqlx::query(PLUGIN_ACCOUNTS_SELECT)
            .bind(provider_kind)
            .bind(cursor)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(|source| postgres_unavailable("list plugin accounts", source))?;
        rows.into_iter().map(account_summary_from_row).collect()
    }

    async fn list_provider_accounts(
        &self,
        provider_kind: Option<&str>,
        include_disabled: bool,
    ) -> StoreResult<Vec<ProviderAccountSummary>> {
        self.list_provider_account_rows(
            ACCOUNT_SUMMARY_SELECT,
            provider_kind,
            include_disabled,
            None,
            None,
        )
        .await?
        .into_iter()
        .map(account_summary_from_row)
        .collect()
    }

    async fn insert_provider_account(&self, account: NewProviderAccount) -> StoreResult<()> {
        account.validate()?;
        let credential_state = account.credential_state;
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(|source| postgres_unavailable("begin provider account insert", source))?;
        let proxy_id = match account.outbound_proxy.as_ref() {
            Some(proxy) => Some(
                super::super::proxies::ensure_proxy_for_url(&mut transaction, proxy, None)
                    .await?
                    .0,
            ),
            None => None,
        };
        sqlx::query(
            "insert into provider_accounts (
               outbound_proxy_url, outbound_proxy_id, id, provider_kind, name, email, upstream_user_id,
               upstream_account_id, plan_type, authentication_kind, provider_credentials_json, credential_revision,
               has_refresh_token, access_token_expires_at, next_refresh_at, enabled,
               concurrency_limit, rpm_limit, weight, model_access_json, credential_state, provider_quota_json,
               credential_observed_at, quota_access_observed_at, quota_observed_at, created_at, updated_at
             ) values (
               $18, $19, $1, $2, $3, $4, $5, $6, $7, $8, $9, 1, $10, $11, $12, $13,
               $14, $21, $15, coalesce($20, '{\"mode\":\"all\",\"models\":[]}'::jsonb), $16, null, $17, null, null, now(), greatest(now(), $17)
             )",
        )
        .bind(account.id)
        .bind(account.provider_kind)
        .bind(account.name)
        .bind(account.email)
        .bind(account.upstream_user_id)
        .bind(account.upstream_account_id)
        .bind(account.plan_type)
        .bind(account.authentication_kind)
        .bind(account.provider_credentials_json.as_value())
        .bind(account.has_refresh_token)
        .bind(account.access_token_expires_at)
        .bind(account.next_refresh_at)
        .bind(account.enabled)
        .bind(account.concurrency_limit.map(|limit| i64::from(limit.get())))
        .bind(i16::try_from(account.weight.get()).map_err(|source| invalid("invalid weight").with_source(source))?)
        .bind(credential_state.as_str())
        .bind(account.credential_observed_at)
        .bind(account.outbound_proxy.as_ref().map(|proxy| proxy.expose_url()))
        .bind(proxy_id)
        .bind(account.model_access.as_ref().map(sqlx::types::Json))
        .bind(account.rpm_limit.map(i64::from))
        .execute(&mut *transaction)
        .await
        .map_err(|source| postgres_unavailable("insert provider account", source))?;
        transaction
            .commit()
            .await
            .map_err(|source| postgres_unavailable("commit provider account insert", source))?;
        Ok(())
    }

    async fn update_provider_account(&self, account: UpdateProviderAccount) -> StoreResult<bool> {
        require_nonempty(ENTITY, "id", &account.id)?;
        let result = sqlx::query(
            "update provider_accounts
             set name = $2, email = $3, plan_type = $4, updated_at = greatest(now(), updated_at)
             where id = $1",
        )
        .bind(account.id)
        .bind(account.name)
        .bind(account.email)
        .bind(account.plan_type)
        .execute(&self.pool)
        .await
        .map_err(|source| postgres_unavailable("update provider account", source))?;
        Ok(result.rows_affected() == 1)
    }

    async fn compare_and_swap_credentials(
        &self,
        update: ProviderCredentialUpdate,
    ) -> StoreResult<Revision> {
        require_nonempty(ENTITY, "account_id", &update.account_id)?;
        validate_object_size(
            "provider_credentials_json",
            &update.provider_credentials_json,
            CREDENTIALS_MAX_BYTES,
        )?;
        if !update.has_refresh_token && update.next_refresh_at.is_some() {
            return Err(invalid("next_refresh_at requires a refresh token"));
        }
        let next = sqlx::query_scalar::<_, i64>(
            "update provider_accounts
             set quota_warmup_state = case when $7 then quota_warmup_state else '{}'::jsonb end, quota_warmup_revision = provider_accounts.quota_warmup_revision + 1, provider_quota_json = case when $7 then provider_quota_json else null end, quota_paused = case when $7 then quota_paused else false end,
                 quota_observed_at = case when $7 then quota_observed_at else null end,
                 quota_group_limited_until = case when $7 then quota_group_limited_until else null end,
                 provider_credentials_json = $3,
                 credential_revision = credential_revision + 1,
                 has_refresh_token = $4,
                 access_token_expires_at = case when $8 then access_token_expires_at else $5 end,
                 next_refresh_at = $6,
                 updated_at = greatest(now(), updated_at)
             where id = $1 and credential_revision = $2
             returning credential_revision",
        )
        .bind(&update.account_id)
        .bind(to_i64(update.expected_revision.get())?)
        .bind(update.provider_credentials_json.as_value())
        .bind(update.has_refresh_token)
        .bind(update.access_token_expires_at)
        .bind(update.next_refresh_at)
        .bind(update.preserve_profile)
        .bind(update.preserve_access_token_expiry)
        .fetch_optional(&self.pool)
        .await
        .map_err(|source| postgres_unavailable("compare and swap provider credentials", source))?
        .ok_or(StoreError::Conflict {
            source: None,
            entity: ENTITY,
            id: update.account_id.clone(),
            kind: ConflictKind::StaleRevision,
        })?;
        let revision = Revision::new(to_u64(next)?)?;
        self.advance_protection_revision(&update.account_id, revision)
            .await;
        Ok(revision)
    }

    async fn apply_provider_account_state(
        &self,
        update: ProviderAccountStateUpdate,
    ) -> StoreResult<bool> {
        update.validate()?;
        let result = sqlx::query(
            "update provider_accounts
             set credential_state = $3,
                 credential_observed_at = $4,
                 last_error_reason = $5,
                 last_error_message = $6,
                 updated_at = greatest(now(), updated_at, $4)
             where id = $1 and credential_revision = $2
               and (credential_observed_at is null or credential_observed_at <= $4)",
        )
        .bind(update.account_id)
        .bind(to_i64(update.expected_revision.get())?)
        .bind(update.credential_state.as_str())
        .bind(update.credential_observed_at)
        .bind(update.error_reason.map(AccountErrorReason::as_str))
        .bind(update.message.as_deref())
        .execute(&self.pool)
        .await
        .map_err(|source| postgres_unavailable("apply provider account state", source))?;
        Ok(result.rows_affected() == 1)
    }

    async fn set_provider_account_enabled(&self, id: &str, enabled: bool) -> StoreResult<bool> {
        require_nonempty(ENTITY, "id", id)?;
        let result = sqlx::query(
            "update provider_accounts set enabled = $2, updated_at = greatest(now(), updated_at) where id = $1",
        )
        .bind(id)
        .bind(enabled)
        .execute(&self.pool)
        .await
        .map_err(|source| postgres_unavailable("set provider account enabled state", source))?;
        Ok(result.rows_affected() == 1)
    }

    async fn apply_provider_quota_access(
        &self,
        account_id: &str,
        expected_revision: Revision,
        state: QuotaState,
    ) -> StoreResult<bool> {
        write_quota_access(&self.pool, account_id, expected_revision, state).await
    }

    async fn touch_provider_quota_observation(
        &self,
        account_id: &str,
        expected_revision: Revision,
        observed_at: DateTime<Utc>,
    ) -> StoreResult<bool> {
        require_nonempty(ENTITY, "account_id", account_id)?;
        let result = sqlx::query(
            "update provider_accounts
             set quota_observed_at = $3, updated_at = greatest(now(), updated_at, $3)
             where id = $1 and credential_revision = $2
               and provider_quota_json is not null
               and (quota_observed_at is null or quota_observed_at <= $3)",
        )
        .bind(account_id)
        .bind(to_i64(expected_revision.get())?)
        .bind(observed_at)
        .execute(&self.pool)
        .await
        .map_err(|source| postgres_unavailable("touch provider quota observation", source))?;
        Ok(result.rows_affected() == 1)
    }

    async fn delete_provider_account(&self, id: &str) -> StoreResult<bool> {
        require_nonempty(ENTITY, "id", id)?;
        let result = sqlx::query("delete from provider_accounts where id = $1 and not enabled")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|source| postgres_unavailable("delete disabled provider account", source))?;
        Ok(result.rows_affected() == 1)
    }
}

#[async_trait]
impl ProviderAccountAdminRepository for PgProviderAccountRepository {
    async fn export_provider_accounts(
        &self,
        scope: ProviderAccountAdminScope,
        account_ids: Vec<String>,
    ) -> StoreResult<Vec<ProviderAccountRecord>> {
        scope.validate()?;
        validate_admin_account_ids(&account_ids)?;
        let records =
            Self::load_scoped_records(&self.pool, &scope.provider_kind, &account_ids, None).await?;
        if records.len() != account_ids.len() {
            return Err(invalid(
                "one or more exported accounts are missing or outside the Provider scope",
            ));
        }
        Ok(records)
    }

    async fn import_provider_accounts(
        &self,
        command: ImportProviderAccounts,
    ) -> StoreResult<ProviderAccountAdminImport> {
        self.import_with_task(command, None).await
    }

    async fn rotate_provider_account(
        &self,
        command: RotateProviderAccount,
    ) -> StoreResult<ProviderAccountAdminRotation> {
        let mut transaction = self.pool.begin().await.map_err(|source| {
            postgres_unavailable("begin provider account admin rotation", source)
        })?;
        let account_id = command.credential.account_id.clone();
        let result =
            rotate_provider_account_admin_in_transaction(&mut transaction, command, false).await;
        let rotation =
            finish_admin_transaction(transaction, result, "provider account admin rotation")
                .await?;
        self.advance_protection_revision(&account_id, rotation.credential_revision)
            .await;
        Ok(rotation)
    }

    async fn batch_update_provider_accounts_admin(
        &self,
        command: BatchUpdateProviderAccountsAdmin,
    ) -> StoreResult<Revision> {
        validate_batch_update_account_ids(&command.account_ids)?;
        if let Some(group_ids) = &command.group_ids {
            validate_batch_update_group_ids(group_ids)?;
        }
        let mut transaction = self.pool.begin().await.map_err(|source| {
            postgres_unavailable("begin provider account admin state change", source)
        })?;
        let result = async {
            let revision = bump_config_revision_in_transaction(&mut transaction).await?;
            let mut changed = BTreeSet::new();
            if command.quota_settings.is_some() {
                for id in &command.account_ids {
                    let pause = command.pauses.get(id).ok_or_else(|| invalid("缺少额度桶设置结论"))?;
                    if pause.previous_settings != pause.settings {
                        changed.insert("quota_settings".to_owned());
                    }
                    let updated = sqlx::query("update provider_accounts set quota_settings = $2, quota_paused = $3
                        where id = $1 and credential_revision = $4 and quota_settings = $6
                          and ($7 or (quota_observed_at is not distinct from $5
                                      and quota_access_observed_at is not distinct from $8))")
                        .bind(id).bind(sqlx::types::Json(&pause.settings)).bind(pause.paused)
                        .bind(to_i64(pause.revision.get())?).bind(pause.observed_at)
                        .bind(sqlx::types::Json(&pause.previous_settings)).bind(pause.settings.is_empty())
                        .bind(pause.access_observed_at)
                        .execute(&mut *transaction).await.map_err(|source| postgres_unavailable("set account quota settings", source))?;
                    if updated.rows_affected() == 0 {
                        return Err(StoreError::Conflict { source: None, entity: ENTITY, id: id.clone(), kind: ConflictKind::StaleRevision });
                    }
                }
            }
            changed.extend(update_provider_accounts_scheduling_in_transaction(
                &mut transaction,
                &command.account_ids,
                SchedulingUpdate {
                    enabled: command.enabled,
                    concurrency_limit: command.concurrency_limit,
                    rpm_limit: command.rpm_limit,
                    weight: command.weight,
                    model_access: command.model_access.as_ref(),
                    outbound_proxy: command.outbound_proxy.as_ref(),
                },
            )
            .await?);
            if let Some(enabled) = command.auto_use_quota_credits {
                let update = sqlx::query("update provider_accounts set auto_use_quota_credits = $2 where id = any($1) and auto_use_quota_credits <> $2")
                    .bind(&command.account_ids).bind(enabled).execute(&mut *transaction).await
                    .map_err(|source| postgres_unavailable("set account quota credits policy", source))?;
                if update.rows_affected() > 0 {
                    changed.insert("auto_use_quota_credits".to_owned());
                }
            }
            if let Some(group_ids) = &command.group_ids
                && replace_account_group_assignments_in_transaction(&mut transaction, &command.account_ids, group_ids).await?
            {
                changed.insert("groups".to_owned());
            }
            if set_platform_icon(&mut transaction, &command.account_ids, command.platform_icon.as_deref()).await? {
                changed.insert("platform_icon".to_owned());
            }
            if let Some(notes) = command.notes.as_deref()
                && update_provider_account_notes_in_transaction(&mut transaction, &command.account_ids, notes).await?
            {
                changed.insert("notes".to_owned());
            }
            if let Some(name) = command.name.as_deref()
                && update_provider_account_name_in_transaction(&mut transaction, &command.account_ids, name).await?
            {
                changed.insert("name".to_owned());
            }
            let mut audit = command.audit;
            audit.changed_fields = changed.into_iter().collect();
            append_admin_audit_event_in_transaction(&mut transaction, audit, revision).await?;
            Ok(revision)
        }
        .await;
        finish_admin_transaction(transaction, result, "provider account admin state change").await
    }

    async fn recover_provider_account_admin(
        &self,
        command: RecoverProviderAccount,
    ) -> StoreResult<Revision> {
        validate_admin_account_ids(std::slice::from_ref(&command.account_id))?;
        let mut transaction = self.pool.begin().await.map_err(|source| {
            postgres_unavailable("begin provider account admin recovery", source)
        })?;
        let result = async {
            let revision = bump_config_revision_in_transaction(&mut transaction).await?;
            let recovered = sqlx::query_scalar::<_, String>(
                "update provider_accounts
                 set enabled = true,
                     credential_state = case when credential_state = 'unknown' then 'unknown' else 'ready' end,
                     credential_observed_at = now(),
                     access_token_expires_at = case
                         when access_token_expires_at <= now() then null
                         else access_token_expires_at
                     end,
                     provider_quota_json = null, quota_group_limited_until = null, quota_paused = false, quota_warmup_state = '{}'::jsonb, quota_warmup_revision = provider_accounts.quota_warmup_revision + 1,
                     quota_observed_at = null,
                     quota_access_state = 'allowed',
                     quota_evidence = null,
                     quota_access_observed_at = now(),
                     quota_reset_at = null,
                     quota_exhaustion_deadline = null,
                     quota_limit_window_minutes = null,
                     last_error_reason = null,
                     last_error_message = null,
                     updated_at = greatest(now(), updated_at)
                 where id = $1
                 returning id",
            )
            .bind(&command.account_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(|source| postgres_unavailable("recover provider account state", source))?
            .ok_or_else(|| StoreError::NotFound {
                source: None,
                entity: ENTITY,
                id: command.account_id.clone(),
            })?;
            append_admin_audit_event_in_transaction(&mut transaction, command.audit, revision)
                .await?;
            Ok((revision, recovered))
        }
        .await;
        finish_admin_transaction(transaction, result, "provider account admin recovery")
            .await
            .map(|(revision, _)| revision)
    }

    async fn delete_provider_accounts_admin(
        &self,
        command: DeleteProviderAccounts,
    ) -> StoreResult<Revision> {
        command.scope.validate()?;
        validate_admin_account_ids(&command.account_ids)?;
        let mut transaction = self.pool.begin().await.map_err(|source| {
            postgres_unavailable("begin provider account admin deletion", source)
        })?;
        let result = async {
            let revision = bump_config_revision_in_transaction(&mut transaction).await?;
            delete_provider_accounts_in_transaction(
                &mut transaction,
                &command.scope,
                &command.account_ids,
            )
            .await?;
            append_admin_audit_event_in_transaction(&mut transaction, command.audit, revision)
                .await?;
            Ok(revision)
        }
        .await;
        finish_admin_transaction(transaction, result, "provider account admin deletion").await
    }
}

/// 调用方已锁定配置行，分组和账号设置在同一事务内比较，避免覆盖并发管理写入
pub(in crate::postgres) async fn update_plugin_scheduling(
    tx: &mut Transaction<'_, Postgres>,
    command: &mut gateway_admin::model::plugin_resources::AccountSchedulingUpdate,
) -> StoreResult<Vec<String>> {
    let id = command.account_id.as_str();
    let expected = &mut command.expected;
    let new = &mut command.replacement;
    for groups in [&mut expected.group_ids, &mut new.group_ids] {
        validate_batch_update_group_ids(groups)?;
        groups.sort_unstable();
    }
    let group_ids: Vec<_> = expected
        .group_ids
        .iter()
        .map(AccountGroupId::as_str)
        .collect();
    let matches = sqlx::query_scalar::<_, bool>(
        r#"select name=$2 and enabled=$3 and concurrency_limit is not distinct from $4
             and weight=$5 and array(select account_group_id from account_group_accounts
                where provider_account_id=$1 order by account_group_id collate "C")=$6::text[]
           from provider_accounts where id=$1 for update"#,
    )
    .bind(id)
    .bind(&expected.name)
    .bind(expected.enabled)
    .bind(
        expected
            .concurrency_limit
            .map(|limit| i64::from(limit.get())),
    )
    .bind(i32::from(expected.weight.get()))
    .bind(group_ids)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| postgres_unavailable("compare account scheduling", e))?
    .ok_or_else(|| StoreError::NotFound {
        source: None,
        entity: ENTITY,
        id: id.to_owned(),
    })?;
    if !matches {
        return Err(StoreError::Conflict {
            source: None,
            entity: ENTITY,
            id: id.to_owned(),
            kind: ConflictKind::StaleRevision,
        });
    }
    if expected == new {
        return Ok(Vec::new());
    }
    let ids = [id.to_owned()];
    let mut changed = update_provider_accounts_scheduling_in_transaction(
        tx,
        &ids,
        SchedulingUpdate {
            enabled: Some(new.enabled),
            concurrency_limit: Some(new.concurrency_limit),
            weight: Some(new.weight),
            rpm_limit: None,
            model_access: None,
            outbound_proxy: None,
        },
    )
    .await?;
    if expected.group_ids != new.group_ids
        && replace_account_group_assignments_in_transaction(tx, &ids, &new.group_ids).await?
    {
        changed.push("groups".to_owned());
    }
    if expected.name != new.name
        && update_provider_account_name_in_transaction(tx, &ids, &new.name).await?
    {
        changed.push("name".to_owned());
    }
    Ok(changed)
}

async fn update_provider_account_name_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    account_ids: &[String],
    name: &str,
) -> StoreResult<bool> {
    let result = sqlx::query(
        "update provider_accounts set name = $2
         where id = any($1::text[]) and name is distinct from $2",
    )
    .bind(account_ids)
    .bind(name.trim())
    .execute(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("update provider account name", source))?;
    Ok(result.rows_affected() > 0)
}

async fn set_platform_icon(
    transaction: &mut Transaction<'_, Postgres>,
    ids: &[String],
    icon: Option<&str>,
) -> StoreResult<bool> {
    let Some(icon) = icon else { return Ok(false) };
    let result = sqlx::query(
        "update provider_accounts set platform_icon = nullif($2, '')
         where id = any($1) and platform_icon is distinct from nullif($2, '')",
    )
    .bind(ids)
    .bind(icon)
    .execute(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("set account platform icon", source))?;
    Ok(result.rows_affected() > 0)
}

async fn update_provider_account_notes_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    account_ids: &[String],
    notes: &str,
) -> StoreResult<bool> {
    let result = sqlx::query(
        "update provider_accounts set notes = nullif($2, '')
         where id = any($1::text[]) and notes is distinct from nullif($2, '')",
    )
    .bind(account_ids)
    .bind(notes.trim())
    .execute(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("update provider account notes", source))?;
    Ok(result.rows_affected() > 0)
}

async fn replace_account_group_assignments_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    account_ids: &[String],
    group_ids: &[AccountGroupId],
) -> StoreResult<bool> {
    let group_ids = group_ids
        .iter()
        .map(|group_id| group_id.as_str().to_owned())
        .collect::<Vec<_>>();
    if !group_ids.is_empty() {
        let known_group_count = sqlx::query_scalar::<_, i64>(
            "select count(*)::bigint from account_groups where id = any($1::text[])",
        )
        .bind(&group_ids)
        .fetch_one(&mut **transaction)
        .await
        .map_err(|source| postgres_unavailable("validate account group assignment", source))?;
        if usize::try_from(known_group_count).ok() != Some(group_ids.len()) {
            return Err(StoreError::NotFound {
                source: None,
                entity: "account group",
                id: "one or more group IDs".to_owned(),
            });
        }
    }
    let removed = sqlx::query(
        "delete from account_group_accounts where provider_account_id = any($1::text[])
         and not (account_group_id = any($2::text[]))",
    )
    .bind(account_ids)
    .bind(&group_ids)
    .execute(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("clear account group assignments", source))?;
    if group_ids.is_empty() {
        return Ok(removed.rows_affected() > 0);
    }
    let added = sqlx::query(
        "insert into account_group_accounts
         (account_group_id, provider_account_id, created_at)
         select group_id, account_id, now()
         from unnest($1::text[]) group_id
         cross join unnest($2::text[]) account_id
         on conflict (account_group_id, provider_account_id) do nothing",
    )
    .bind(group_ids)
    .bind(account_ids)
    .execute(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("assign accounts to groups", source))?;
    Ok(removed.rows_affected() > 0 || added.rows_affected() > 0)
}

pub(crate) async fn upsert_provider_account_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    account: &NewProviderAccount,
) -> StoreResult<(String, Revision)> {
    account.validate()?;
    let credential_state = account.credential_state;
    let proxy_id = match account.outbound_proxy.as_ref() {
        Some(proxy) => Some(
            super::super::proxies::ensure_proxy_for_url(transaction, proxy, None)
                .await?
                .0,
        ),
        None => None,
    };
    let imported = sqlx::query_as::<_, (String, i64)>(
        "insert into provider_accounts (
           outbound_proxy_url, outbound_proxy_id, id, provider_kind, name, email, upstream_user_id,
           upstream_account_id, plan_type, authentication_kind, provider_credentials_json, credential_revision,
           has_refresh_token, access_token_expires_at, next_refresh_at, enabled,
           concurrency_limit, rpm_limit, weight, model_access_json, credential_state, provider_quota_json,
           credential_observed_at, quota_access_observed_at, quota_observed_at, created_at, updated_at
         ) values (
           $18, $19, $1, $2, $3, $4, $5, $6, $7, $8, $9, 1, $10, $11, $12, $13,
           $14, $22, $15, coalesce($20, '{\"mode\":\"all\",\"models\":[]}'::jsonb), $16, null, $17, null, null, now(), greatest(now(), $17)
         )
         on conflict (
           provider_kind,
           upstream_user_id,
           (coalesce(upstream_account_id, ''))
         ) do update set
           model_access_json = coalesce($20, provider_accounts.model_access_json),
           name = excluded.name,
           email = excluded.email,
           plan_type = case when $21 and provider_accounts.authentication_kind = excluded.authentication_kind
                           then coalesce(excluded.plan_type, provider_accounts.plan_type) else excluded.plan_type end,
           authentication_kind = excluded.authentication_kind,
           provider_credentials_json = excluded.provider_credentials_json,
           outbound_proxy_url = coalesce(excluded.outbound_proxy_url, provider_accounts.outbound_proxy_url),
           outbound_proxy_id = coalesce(excluded.outbound_proxy_id, provider_accounts.outbound_proxy_id),
           credential_revision = provider_accounts.credential_revision + 1,
           has_refresh_token = excluded.has_refresh_token,
           access_token_expires_at = excluded.access_token_expires_at,
           next_refresh_at = excluded.next_refresh_at,
           enabled = excluded.enabled,
           credential_state = excluded.credential_state,
           (provider_quota_json, quota_observed_at, quota_group_limited_until) = (
               select provider_accounts.provider_quota_json, provider_accounts.quota_observed_at, provider_accounts.quota_group_limited_until
               where provider_accounts.quota_paused or excluded.outbound_proxy_url is null
                  or provider_accounts.outbound_proxy_url is not distinct from excluded.outbound_proxy_url
           ),
           quota_warmup_revision = provider_accounts.quota_warmup_revision + 1,
           credential_observed_at = excluded.credential_observed_at,
           last_error_reason = null,
           last_error_message = null,
           updated_at = greatest(now(), provider_accounts.updated_at, excluded.credential_observed_at)
         returning id, credential_revision",
    )
    .bind(&account.id)
    .bind(&account.provider_kind)
    .bind(&account.name)
    .bind(&account.email)
    .bind(&account.upstream_user_id)
    .bind(&account.upstream_account_id)
    .bind(&account.plan_type)
    .bind(&account.authentication_kind)
    .bind(account.provider_credentials_json.as_value())
    .bind(account.has_refresh_token)
    .bind(account.access_token_expires_at)
    .bind(account.next_refresh_at)
    .bind(account.enabled)
    .bind(account.concurrency_limit.map(|limit| i64::from(limit.get())))
    .bind(i16::try_from(account.weight.get()).map_err(|source| invalid("invalid weight").with_source(source))?)
    .bind(credential_state.as_str())
    .bind(account.credential_observed_at)
    .bind(account.outbound_proxy.as_ref().map(|proxy| proxy.expose_url()))
    .bind(proxy_id)
    .bind(account.model_access.as_ref().map(sqlx::types::Json))
    .bind(account.preserve_catalog_etag.is_some())
    .bind(account.rpm_limit.map(i64::from))
    .fetch_optional(&mut **transaction)
    .await
    .map_err(|error| {
        if error
            .as_database_error()
            .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
        {
            StoreError::Conflict {
                source: Some(error.into()),
                entity: ENTITY,
                id: account.id.clone(),
                kind: ConflictKind::InvalidTransition,
            }
        } else {
            postgres_unavailable("upsert provider account in admin transaction", error)
        }
    })?
    .ok_or_else(|| StoreError::Conflict {
        source: None,
        entity: ENTITY,
        id: account.id.clone(),
        kind: ConflictKind::InvalidTransition,
    })?;
    let (id, revision) = imported;
    if revision > 1 {
        let carried = match &account.preserve_catalog_etag {
            Some(etag) => PgProviderAccountRepository::carry_model_catalog(
                transaction,
                &id,
                revision - 1,
                revision,
                etag,
            )
            .await
            .map_err(|error| postgres_unavailable("carry imported account catalog", error))?,
            None => false,
        };
        // 目录无法续接时，一并清除依赖旧模型和套餐的额度观测
        if !carried {
            sqlx::query("update provider_accounts set
                plan_type = $2,
                provider_quota_json = null, quota_group_limited_until = null, quota_paused = false, quota_warmup_state = '{}'::jsonb,
                quota_access_state = 'unknown', quota_evidence = null, quota_access_observed_at = null,
                quota_reset_at = null, quota_exhaustion_deadline = null, quota_limit_window_minutes = null,
                quota_observed_at = null where id = $1")
                .bind(&id)
                .bind(&account.plan_type)
                .execute(&mut **transaction)
                .await
                .map_err(|error| postgres_unavailable("reset imported account quota", error))?;
        }
    }
    Ok((id, Revision::new(to_u64(revision)?)?))
}

pub(crate) async fn rotate_provider_account_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    scope: &ProviderAccountAdminScope,
    profile: &UpdateProviderAccount,
    replacement_identity: Option<&ProviderAccountIdentity>,
    update: &ProviderCredentialUpdate,
    reauthorization: bool,
) -> StoreResult<Revision> {
    let replace_identity = replacement_identity.is_some();
    // 同身份重新授权会更新账号资料，额度及本周期的预热进度仍属于该身份
    let preserve_quota = !replace_identity && (reauthorization || update.preserve_profile);
    let upstream_user_id = replacement_identity.map(ProviderAccountIdentity::upstream_user_id);
    let upstream_account_id =
        replacement_identity.and_then(ProviderAccountIdentity::upstream_account_id);
    // 事务时间可能早于应用写入的额度观测，保留既有时间下界，避免轮换破坏时间约束
    let previous = to_i64(update.expected_revision.get())?;
    let next = sqlx::query_scalar::<_, i64>(
        "update provider_accounts
         set name = case when $14 or $16 then name else $4 end,
             email = case when $14 then email else $5 end,
             plan_type = case when $14 then plan_type else $6 end,
             quota_warmup_state = case when $18 then quota_warmup_state else '{}'::jsonb end,
             quota_warmup_revision = provider_accounts.quota_warmup_revision + 1,
             provider_quota_json = case when $18 then provider_quota_json else null end,
             quota_paused = case when $18 then quota_paused else false end,
             quota_observed_at = case when $18 then quota_observed_at else null end,
             quota_group_limited_until = case when $18 then quota_group_limited_until else null end,
             quota_access_state = case when $11 then 'unknown' else quota_access_state end,
             quota_evidence = case when $11 then null else quota_evidence end,
             quota_access_observed_at = case when $11 then null else quota_access_observed_at end,
             quota_reset_at = case when $11 then null else quota_reset_at end,
             quota_exhaustion_deadline = case when $11 then null else quota_exhaustion_deadline end,
             quota_limit_window_minutes = case when $11 then null else quota_limit_window_minutes end,
             provider_credentials_json = $7,
             credential_revision = credential_revision + 1,
             has_refresh_token = $8,
             access_token_expires_at = case when $17 then access_token_expires_at else $9 end,
             next_refresh_at = $10,
             upstream_user_id = case when $11::boolean then $12::text else upstream_user_id end,
             upstream_account_id = case when $11::boolean then $13::text else upstream_account_id end,
             credential_state = case
                 when $15::boolean then credential_state
                 when $11::boolean or credential_state <> 'unknown' then 'ready'
                 else 'unknown'
             end,
             credential_observed_at = case
                 when $15::boolean then credential_observed_at
                 else now()
             end,
             last_error_reason = case when not $15::boolean then null else last_error_reason end,
             last_error_message = case when not $15::boolean then null else last_error_message end,
             updated_at = greatest(now(), updated_at)
         where id = $1 and provider_kind = $2
           and credential_revision = $3
         returning credential_revision",
    )
    .bind(&update.account_id)
    .bind(&scope.provider_kind)
    .bind(previous)
    .bind(&profile.name)
    .bind(&profile.email)
    .bind(&profile.plan_type)
    .bind(update.provider_credentials_json.as_value())
    .bind(update.has_refresh_token)
    .bind(update.access_token_expires_at)
    .bind(update.next_refresh_at)
    .bind(replace_identity)
    .bind(upstream_user_id)
    .bind(upstream_account_id)
    .bind(update.preserve_profile)
    .bind(update.preserve_credential_state)
    .bind(reauthorization)
    .bind(update.preserve_access_token_expiry)
    .bind(preserve_quota)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(|error| {
        if error
            .as_database_error()
            .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
        {
            StoreError::Conflict {
                source: Some(error.into()),
                entity: ENTITY,
                id: update.account_id.clone(),
                kind: ConflictKind::InvalidTransition,
            }
        } else {
            postgres_unavailable("rotate provider account in admin transaction", error)
        }
    })?
    .ok_or_else(|| StoreError::Conflict {
        source: None,
        entity: ENTITY,
        id: update.account_id.clone(),
        kind: ConflictKind::StaleRevision,
    })?;
    if let Some(etag) = update.preserve_catalog_etag.as_deref()
        && !replace_identity
    {
        PgProviderAccountRepository::carry_model_catalog(
            transaction,
            &update.account_id,
            previous,
            next,
            etag,
        )
        .await
        .map_err(|error| postgres_unavailable("carry account model catalog", error))?;
    }
    Revision::new(to_u64(next)?)
}

struct SchedulingUpdate<'a> {
    enabled: Option<bool>,
    concurrency_limit: Option<Option<AccountConcurrencyLimit>>,
    rpm_limit: Option<Option<u32>>,
    weight: Option<AccountWeight>,
    model_access: Option<&'a gateway_core::account::AccountModelAccess>,
    outbound_proxy: Option<&'a gateway_admin::model::proxies::AccountProxySelection>,
}

async fn update_provider_accounts_scheduling_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    account_ids: &[String],
    update: SchedulingUpdate<'_>,
) -> StoreResult<Vec<String>> {
    let SchedulingUpdate {
        enabled,
        concurrency_limit,
        rpm_limit,
        weight,
        model_access,
        outbound_proxy,
    } = update;
    let (proxy_id, proxy) = match outbound_proxy {
        Some(selection) => {
            super::super::proxies::resolve_proxy_selection(transaction, selection).await?
        }
        None => (None, None),
    };
    // 只把发生变化的列名交给审计，代理地址在数据库内比较
    let (updated, changed) = sqlx::query_as::<_, (i64, Vec<String>)>(
        "with saved as (update provider_accounts
         set enabled = coalesce($2, enabled), concurrency_limit = case when $9 then $3 else concurrency_limit end,
             rpm_limit = case when $10 then $11 else rpm_limit end, weight = coalesce($4, weight), updated_at = greatest(now(), updated_at),
             (provider_quota_json, quota_observed_at, quota_group_limited_until) = (
                 select provider_quota_json, quota_observed_at, quota_group_limited_until
                 where quota_paused or not $5 or outbound_proxy_url is not distinct from $6
             ),
             outbound_proxy_url = case when $5 then $6 else outbound_proxy_url end,
             outbound_proxy_id = case when $5 then $7 else outbound_proxy_id end,
             model_access_json = coalesce($8, model_access_json)
         where id = any($1::text[])
         returning id, enabled, concurrency_limit, rpm_limit, weight, model_access_json, outbound_proxy_id, outbound_proxy_url)
         select count(*), array_remove(array[
             case when bool_or(a.enabled is distinct from s.enabled) then 'enabled' end,
             case when bool_or(a.concurrency_limit is distinct from s.concurrency_limit) then 'concurrency_limit' end,
             case when bool_or(a.rpm_limit is distinct from s.rpm_limit) then 'rpm_limit' end,
             case when bool_or(a.weight is distinct from s.weight) then 'weight' end,
             case when bool_or(a.model_access_json is distinct from s.model_access_json) then 'model_access' end,
             case when bool_or(a.outbound_proxy_id is distinct from s.outbound_proxy_id
                     or a.outbound_proxy_url is distinct from s.outbound_proxy_url) then 'outbound_proxy' end
         ], null)
         from saved s join provider_accounts a using (id)",
    )
    .bind(account_ids)
    .bind(enabled)
    .bind(concurrency_limit.flatten().map(|limit| i64::from(limit.get())))
    .bind(weight.map(|weight| i16::try_from(weight.get())).transpose().map_err(|source| invalid("invalid weight").with_source(source))?)
    .bind(outbound_proxy.is_some())
    .bind(proxy.as_ref().map(gateway_core::account::OutboundProxy::expose_url))
    .bind(proxy_id)
    .bind(model_access.map(sqlx::types::Json))
    .bind(concurrency_limit.is_some())
    .bind(rpm_limit.is_some())
    .bind(rpm_limit.flatten().map(i64::from))
    .fetch_one(&mut **transaction)
    .await
    .map_err(|source| postgres_unavailable("set provider accounts state in admin transaction", source))?;
    let expected = account_ids.iter().collect::<BTreeSet<_>>().len();
    if usize::try_from(updated).ok() == Some(expected) {
        Ok(changed)
    } else {
        Err(StoreError::NotFound {
            source: None,
            entity: ENTITY,
            id: "one or more provider account IDs".to_owned(),
        })
    }
}

pub(crate) async fn delete_provider_accounts_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    scope: &ProviderAccountAdminScope,
    account_ids: &[String],
) -> StoreResult<()> {
    let deleted = sqlx::query_scalar::<_, String>(
        "delete from provider_accounts
         where id = any($1::text[]) and provider_kind = $2
         returning id",
    )
    .bind(account_ids)
    .bind(&scope.provider_kind)
    .fetch_all(&mut **transaction)
    .await
    .map_err(|source| {
        postgres_unavailable("delete provider account in admin transaction", source)
    })?;
    let deleted = deleted.into_iter().collect::<BTreeSet<_>>();
    let expected = account_ids.iter().cloned().collect::<BTreeSet<_>>();
    if deleted == expected {
        Ok(())
    } else {
        Err(invalid(
            "all deleted accounts must exist and match Provider scope",
        ))
    }
}

pub(crate) fn validate_credential_update(update: &ProviderCredentialUpdate) -> StoreResult<()> {
    require_nonempty(ENTITY, "account_id", &update.account_id)?;
    validate_object_size(
        "provider_credentials_json",
        &update.provider_credentials_json,
        CREDENTIALS_MAX_BYTES,
    )?;
    if !update.has_refresh_token && update.next_refresh_at.is_some() {
        return Err(invalid("next_refresh_at requires a refresh token"));
    }
    Ok(())
}

pub(crate) fn validate_admin_account_ids(account_ids: &[String]) -> StoreResult<()> {
    if account_ids.is_empty() || account_ids.len() > MAX_ADMIN_IMPORT_BATCH {
        return Err(invalid(
            "admin account selection must contain between 1 and 200 IDs",
        ));
    }
    let mut unique = BTreeSet::new();
    for account_id in account_ids {
        require_nonempty(ENTITY, "account_id", account_id)?;
        if !unique.insert(account_id.as_str()) {
            return Err(invalid("admin account selection contains duplicate IDs"));
        }
    }
    Ok(())
}

fn validate_batch_update_account_ids(account_ids: &[String]) -> StoreResult<()> {
    const MAX_BATCH_UPDATE_ACCOUNTS: usize = 1000;
    if account_ids.is_empty() || account_ids.len() > MAX_BATCH_UPDATE_ACCOUNTS {
        return Err(invalid(
            "account batch update must contain between 1 and 1000 IDs",
        ));
    }
    let mut unique = BTreeSet::new();
    for account_id in account_ids {
        require_nonempty(ENTITY, "account_id", account_id)?;
        if !unique.insert(account_id.as_str()) {
            return Err(invalid("account batch update contains duplicate IDs"));
        }
    }
    Ok(())
}

pub(super) fn validate_batch_update_group_ids(group_ids: &[AccountGroupId]) -> StoreResult<()> {
    const MAX_BATCH_UPDATE_GROUPS: usize = 1000;
    if group_ids.len() > MAX_BATCH_UPDATE_GROUPS {
        return Err(invalid("account batch update contains too many group IDs"));
    }
    let mut unique = BTreeSet::new();
    if group_ids
        .iter()
        .any(|group_id| !unique.insert(group_id.as_str()))
    {
        return Err(invalid("account batch update contains duplicate group IDs"));
    }
    Ok(())
}

pub(crate) async fn finish_admin_transaction<T>(
    transaction: Transaction<'_, Postgres>,
    result: StoreResult<T>,
    operation: &'static str,
) -> StoreResult<T> {
    match result {
        Ok(value) => {
            transaction
                .commit()
                .await
                .map_err(|source| postgres_unavailable(operation, source))?;
            Ok(value)
        }
        Err(error) => {
            let error = match transaction.rollback().await {
                Ok(()) => error,
                Err(cleanup) => error.with_cleanup(cleanup),
            };
            Err(error)
        }
    }
}

// 授权回执与账号写入需要共享事务；常规导入、刷新和轮换复用同一写入合同
pub(super) async fn import_provider_accounts_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    command: ImportProviderAccounts,
) -> StoreResult<ProviderAccountAdminImport> {
    command.validate()?;
    let revision = bump_config_revision_in_transaction(transaction).await?;
    if let Some(binding) = &command.outbound_proxy {
        let (_, current) = super::super::proxies::resolve_proxy_selection(
            transaction,
            &gateway_admin::model::proxies::AccountProxySelection::Saved(binding.id.clone()),
        )
        .await?;
        if current.as_ref() != Some(&binding.proxy) {
            return Err(StoreError::Conflict {
                source: None,
                entity: "outbound proxy",
                id: binding.id.clone(),
                kind: ConflictKind::StaleRevision,
            });
        }
    }
    let mut account_ids = Vec::with_capacity(command.accounts.len());
    let mut credential_revisions = std::collections::BTreeMap::new();
    let mut created_ids = BTreeSet::new();
    for account in &command.accounts {
        let (id, revision) = upsert_provider_account_in_transaction(transaction, account).await?;
        if revision.get() == 1 {
            created_ids.insert(id.clone());
        }
        credential_revisions.insert(id.clone(), revision);
        account_ids.push(id);
    }
    if let Some(settings) = &command.settings {
        let unique_ids = account_ids
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        update_provider_accounts_scheduling_in_transaction(
            transaction,
            &unique_ids,
            SchedulingUpdate {
                enabled: Some(settings.enabled),
                concurrency_limit: Some(settings.concurrency_limit),
                rpm_limit: settings.rpm_limit,
                weight: Some(settings.weight),
                model_access: settings.model_access.as_ref(),
                outbound_proxy: None,
            },
        )
        .await?;
        replace_account_group_assignments_in_transaction(
            transaction,
            &unique_ids,
            &settings.group_ids,
        )
        .await?;
        set_platform_icon(transaction, &unique_ids, settings.platform_icon.as_deref()).await?;
        if let Some(notes) = settings.notes.as_deref() {
            update_provider_account_notes_in_transaction(transaction, &unique_ids, notes).await?;
        }
        if command.accounts.len() == 1
            && let Some(name) = settings
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
        {
            update_provider_account_name_in_transaction(transaction, &unique_ids, name).await?;
        }
    }
    append_admin_audit_event_in_transaction(transaction, command.audit, revision).await?;
    Ok(ProviderAccountAdminImport {
        created_ids,
        config_revision: revision,
        account_ids,
        credential_revisions,
    })
}

pub(super) async fn rotate_provider_account_admin_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    command: RotateProviderAccount,
    reauthorization: bool,
) -> StoreResult<ProviderAccountAdminRotation> {
    command.scope.validate()?;
    require_nonempty(ENTITY, "account_id", &command.profile.id)?;
    if let Some(identity) = &command.replacement_identity {
        require_nonempty(ENTITY, "upstream_user_id", identity.upstream_user_id())?;
        if let Some(account_id) = identity.upstream_account_id() {
            require_nonempty(ENTITY, "upstream_account_id", account_id)?;
        }
    }
    if command.profile.id != command.credential.account_id {
        return Err(invalid("rotated profile and credential account IDs differ"));
    }
    validate_credential_update(&command.credential)?;
    if let Some(settings) = &command.settings {
        if settings.account_id != command.profile.id {
            return Err(invalid(
                "rotated credential and account settings IDs differ",
            ));
        }
        validate_batch_update_group_ids(&settings.group_ids)?;
    }
    let config_revision = bump_config_revision_in_transaction(transaction).await?;
    let credential_revision = rotate_provider_account_in_transaction(
        transaction,
        &command.scope,
        &command.profile,
        command.replacement_identity.as_ref(),
        &command.credential,
        reauthorization,
    )
    .await?;
    // 凭据 CAS、普通设置和审计共享事务，任何设置失败都回滚凭据更新
    if let Some(settings) = &command.settings {
        let ids = std::slice::from_ref(&settings.account_id);
        update_provider_accounts_scheduling_in_transaction(
            transaction,
            ids,
            SchedulingUpdate {
                enabled: Some(settings.enabled),
                concurrency_limit: Some(settings.concurrency_limit),
                rpm_limit: settings.rpm_limit,
                weight: Some(settings.weight),
                model_access: settings.model_access.as_ref(),
                outbound_proxy: settings.outbound_proxy.as_ref(),
            },
        )
        .await?;
        replace_account_group_assignments_in_transaction(transaction, ids, &settings.group_ids)
            .await?;
        set_platform_icon(transaction, ids, settings.platform_icon.as_deref()).await?;
        if let Some(notes) = settings.notes.as_deref() {
            update_provider_account_notes_in_transaction(transaction, ids, notes).await?;
        }
        if let Some(name) = settings.name.as_deref() {
            update_provider_account_name_in_transaction(transaction, ids, name).await?;
        }
    }
    append_admin_audit_event_in_transaction(transaction, command.audit, config_revision).await?;
    Ok(ProviderAccountAdminRotation {
        config_revision,
        credential_revision,
    })
}

impl PgProviderAccountRepository {
    pub(super) async fn load_account_summaries_in_enabled_groups(
        &self,
        account_ids: &[String],
        group_ids: &[AccountGroupId],
    ) -> StoreResult<Vec<ProviderAccountSummary>> {
        if account_ids.is_empty() || group_ids.is_empty() {
            return Ok(Vec::new());
        }
        let group_ids = group_ids
            .iter()
            .map(AccountGroupId::as_str)
            .collect::<Vec<_>>();
        let rows = sqlx::query(GROUP_ACCOUNTS_SELECT)
            .bind(account_ids)
            .bind(group_ids)
            .fetch_all(&self.pool)
            .await
            .map_err(|source| postgres_unavailable("load account summaries", source))?;
        rows.into_iter().map(account_summary_from_row).collect()
    }
}

/// 真实请求反馈与互联同步共用额度事实写入，调用方可将其并入已有事务
pub(super) async fn write_quota_access<'e, E>(
    executor: E,
    account_id: &str,
    expected_revision: Revision,
    state: QuotaState,
) -> StoreResult<bool>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    require_nonempty(ENTITY, "account_id", account_id)?;
    let observed_at = state
        .observed_at()
        .map(DateTime::<Utc>::from)
        .ok_or_else(|| invalid("quota access change requires observed_at"))?;
    let result = sqlx::query(
        "update provider_accounts
             set quota_access_observed_at = $3, quota_access_state = $4,
                 quota_evidence = $5, quota_reset_at = $6, quota_limit_window_minutes = $7, quota_exhaustion_deadline = $8,
                 updated_at = greatest(now(), updated_at, $3)
             where id = $1 and credential_revision = $2
               and (quota_access_observed_at is null or quota_access_observed_at <= $3)",
    )
    .bind(account_id)
    .bind(to_i64(expected_revision.get())?)
    .bind(observed_at)
    .bind(state.access().as_str())
    .bind(state.evidence().map(QuotaEvidence::as_str))
    .bind(state.reset_at().map(DateTime::<Utc>::from))
    .bind(state.limit_window_minutes().map(i32::from))
    .bind(state.exhaustion_deadline().map(DateTime::<Utc>::from))
    .execute(executor)
    .await
    .map_err(|source| postgres_unavailable("apply provider quota access", source))?;
    Ok(result.rows_affected() == 1)
}

pub(super) async fn write_quota<'e, E>(
    executor: E,
    account_id: &str,
    expected_revision: Revision,
    observation: &gateway_core::account::QuotaObservation,
    quota: JsonObject,
) -> StoreResult<bool>
where
    E: sqlx::Executor<'e, Database = Postgres>,
{
    require_nonempty(ENTITY, "account_id", account_id)?;
    validate_object_size("provider_quota_json", &quota, QUOTA_MAX_BYTES)?;
    let state = observation.state;
    let observed_at = DateTime::<Utc>::from(observation.observed_at);
    let access_observed_at = state.observed_at().map(DateTime::<Utc>::from);
    let merge_base = observation.merge_base;
    // 合并必须推进版本，快照时间不变时只允许补入严格介于两次观测之间的访问事实
    let expected_access = observation
        .quota_pause
        .as_ref()
        .and_then(|d| d.expected_access_observed_at);
    let result = sqlx::query(
        "update provider_accounts
             set provider_quota_json = $3, quota_observed_at = $4, quota_group_limited_until = $16,
                 quota_paused = $10,
                 plan_type = coalesce($9, plan_type),
                 quota_access_state = case
                   when $7::timestamptz is not null
                     and (quota_access_observed_at is null or quota_access_observed_at <= $7)
                   then $5 else quota_access_state end,
                 quota_evidence = case
                   when $7::timestamptz is not null
                     and (quota_access_observed_at is null or quota_access_observed_at <= $7)
                   then $6 else quota_evidence end,
                 quota_access_observed_at = case
                   when $7::timestamptz is not null
                     and (quota_access_observed_at is null or quota_access_observed_at <= $7)
                   then $7 else quota_access_observed_at end,
                 quota_reset_at = case
                   when $7::timestamptz is not null
                     and (quota_access_observed_at is null or quota_access_observed_at <= $7)
                   then $8 else quota_reset_at end,
                 quota_exhaustion_deadline = case
                   when $7::timestamptz is not null
                     and (quota_access_observed_at is null or quota_access_observed_at <= $7)
                   then $15 else quota_exhaustion_deadline end,
                 quota_limit_window_minutes = case
                   when $7::timestamptz is not null
                     and (quota_access_observed_at is null or quota_access_observed_at <= $7)
                   then $14 else quota_limit_window_minutes end,
                 updated_at = greatest(now(), updated_at, $4, $7)
             where id = $1 and credential_revision = $2
               and (quota_observed_at is null or quota_observed_at <= $4)
               and ($11::jsonb is null or (quota_settings = $11 and quota_access_observed_at is not distinct from $17))
               and (not $12 or quota_observed_at is not distinct from $13)
               and (quota_observed_at is distinct from $4 or ($11 is null and not $12)
                    or ($11 is not null and $12 and $7 < $4 and ($17 is null or $17 < $7)))",
    )
    .bind(account_id)
    .bind(to_i64(expected_revision.get())?)
    .bind(quota.as_value())
    .bind(observed_at)
    .bind(state.access().as_str())
    .bind(state.evidence().map(QuotaEvidence::as_str))
    .bind(access_observed_at)
    .bind(state.reset_at().map(DateTime::<Utc>::from))
    .bind(observation.plan_type.as_deref())
    .bind(observation.quota_pause.as_ref().is_some_and(|d| d.paused))
    .bind(
        observation
            .quota_pause
            .as_ref()
            .map(|d| sqlx::types::Json(&d.limits)),
    )
    .bind(merge_base.is_some())
    .bind(merge_base.and_then(|base| base.observed_at).map(DateTime::<Utc>::from))
    .bind(state.limit_window_minutes().map(i32::from))
    .bind(state.exhaustion_deadline().map(DateTime::<Utc>::from))
    .bind(state.group_limited_until().map(DateTime::<Utc>::from))
    .bind(expected_access.map(DateTime::<Utc>::from))
    .execute(executor)
    .await
    .map_err(|source| postgres_unavailable("compare and swap provider quota", source))?;
    Ok(result.rows_affected() == 1)
}
