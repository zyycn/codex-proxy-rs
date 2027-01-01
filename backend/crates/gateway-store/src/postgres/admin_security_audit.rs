//! `admin_users` 与 `admin_audit_events` 的唯一 PostgreSQL owner

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use gateway_admin::model::MutationContext;
use sqlx::{Executor, PgPool, Postgres, QueryBuilder, Transaction};

use crate::{Revision, StoreError, StoreResult, postgres_unavailable, require_nonempty};

const ENTITY: &str = "admin audit event";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminAuditActorKind {
    AdminSession,
    AdminApiKey,
    System,
}

impl AdminAuditActorKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AdminSession => "admin_session",
            Self::AdminApiKey => "admin_api_key",
            Self::System => "system",
        }
    }
}

impl From<gateway_admin::model::auth::AuditActorKind> for AdminAuditActorKind {
    fn from(value: gateway_admin::model::auth::AuditActorKind) -> Self {
        use gateway_admin::model::auth::AuditActorKind;
        match value {
            AuditActorKind::AdminSession => Self::AdminSession,
            AuditActorKind::AdminApiKey => Self::AdminApiKey,
            AuditActorKind::System => Self::System,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminAuditEvent {
    pub id: String,
    pub actor_kind: AdminAuditActorKind,
    pub actor_admin_user_id: Option<String>,
    pub actor_ref: String,
    pub admin_request_id: Option<String>,
    pub action: String,
    pub entity_kind: String,
    pub entity_ref: String,
    pub config_revision: Option<i64>,
    pub changed_fields: Vec<String>,
    pub created_at: DateTime<Utc>,
}

impl AdminAuditEvent {
    pub fn validate(&self) -> StoreResult<()> {
        require_nonempty(ENTITY, "id", &self.id)?;
        require_nonempty(ENTITY, "actor_ref", &self.actor_ref)?;
        require_nonempty(ENTITY, "action", &self.action)?;
        require_nonempty(ENTITY, "entity_kind", &self.entity_kind)?;
        require_nonempty(ENTITY, "entity_ref", &self.entity_ref)?;
        if self.config_revision.is_some_and(|revision| revision <= 0) {
            return Err(invalid("config_revision must be positive"));
        }
        if self.changed_fields.len() > 64
            || self
                .changed_fields
                .iter()
                .any(|field| field.trim().is_empty())
        {
            return Err(invalid(
                "changed_fields must contain at most 64 non-empty names",
            ));
        }
        Ok(())
    }
}

pub(crate) fn mutation_audit(
    context: &MutationContext,
    operation: gateway_admin::model::audit::MutationAuditOperation,
    entity_ref: &str,
    changed_fields: Vec<String>,
) -> AdminAuditEvent {
    let event = gateway_admin::model::audit::MutationAuditIntent {
        operation,
        entity_ref,
    }
    .event(context, changed_fields);
    unversioned_audit_event(event)
}

pub(super) fn unversioned_audit_event(
    event: gateway_admin::model::auth::AdminAuditEvent,
) -> AdminAuditEvent {
    AdminAuditEvent {
        id: event.id,
        actor_kind: event.actor_kind.into(),
        actor_admin_user_id: event.actor_admin_user_id,
        actor_ref: event.actor_ref,
        admin_request_id: event.request_id,
        action: event.action,
        entity_kind: event.entity_kind,
        entity_ref: event.entity_ref,
        config_revision: None,
        changed_fields: event.changed_fields,
        created_at: event.occurred_at,
    }
}

#[async_trait]
pub trait AdminSecurityAuditRepository: Send + Sync {
    async fn password_hash(&self, admin_user_id: &str) -> StoreResult<Option<String>>;

    async fn change_password(
        &self,
        admin_user_id: &str,
        expected_hash: &str,
        password_hash: &str,
        audit: AdminAuditEvent,
    ) -> StoreResult<bool>;

    async fn create_password_hash_if_absent(
        &self,
        admin_user_id: &str,
        password_hash: &str,
    ) -> StoreResult<bool>;

    async fn append_admin_audit_event(&self, event: AdminAuditEvent) -> StoreResult<()>;
}

#[derive(Clone)]
pub struct PgAdminSecurityAuditRepository {
    pool: PgPool,
}

impl PgAdminSecurityAuditRepository {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl AdminSecurityAuditRepository for PgAdminSecurityAuditRepository {
    async fn password_hash(&self, admin_user_id: &str) -> StoreResult<Option<String>> {
        require_nonempty("admin user", "id", admin_user_id)?;
        sqlx::query_scalar("select password_hash from admin_users where id = $1")
            .bind(admin_user_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|source| postgres_unavailable("read admin password hash", source))
    }

    async fn change_password(
        &self,
        admin_user_id: &str,
        expected_hash: &str,
        password_hash: &str,
        audit: AdminAuditEvent,
    ) -> StoreResult<bool> {
        require_nonempty("admin user", "id", admin_user_id)?;
        require_nonempty("admin user", "password_hash", password_hash)?;
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(|source| postgres_unavailable("begin password change", source))?;
        let changed = sqlx::query(
            "update admin_users set password_hash = $3, updated_at = now()
             where id = $1 and password_hash = $2",
        )
        .bind(admin_user_id)
        .bind(expected_hash)
        .bind(password_hash)
        .execute(&mut *transaction)
        .await
        .map_err(|source| postgres_unavailable("change admin password", source))?
        .rows_affected()
            == 1;
        if !changed {
            return Ok(false);
        }
        append_admin_audit_event_in_transaction(&mut transaction, audit, None).await?;
        transaction
            .commit()
            .await
            .map_err(|source| postgres_unavailable("commit password change", source))?;
        Ok(true)
    }

    async fn create_password_hash_if_absent(
        &self,
        admin_user_id: &str,
        password_hash: &str,
    ) -> StoreResult<bool> {
        require_nonempty("admin user", "id", admin_user_id)?;
        require_nonempty("admin user", "password_hash", password_hash)?;
        let result = sqlx::query(
            "insert into admin_users (id, password_hash, created_at, updated_at)
             values ($1, $2, now(), now())
             on conflict (id) do nothing",
        )
        .bind(admin_user_id)
        .bind(password_hash)
        .execute(&self.pool)
        .await
        .map_err(|source| postgres_unavailable("create admin password hash", source))?;
        Ok(result.rows_affected() == 1)
    }

    async fn append_admin_audit_event(&self, event: AdminAuditEvent) -> StoreResult<()> {
        insert_admin_audit_events(&self.pool, &[event]).await
    }
}

pub(crate) async fn append_admin_audit_event_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    mut event: AdminAuditEvent,
    revision: impl Into<Option<Revision>>,
) -> StoreResult<()> {
    event.config_revision = revision
        .into()
        .map(|revision| {
            i64::try_from(revision.get()).map_err(|source| {
                invalid("config revision exceeds PostgreSQL bigint").with_source(source)
            })
        })
        .transpose()?;
    insert_admin_audit_events(&mut **transaction, &[event]).await
}

/// 批量变更与审计共用一个版本。没有成功项时撤销预占的配置版本。
pub(crate) async fn commit_audited_batch(
    mut transaction: Transaction<'_, Postgres>,
    revision: Revision,
    mut events: Vec<AdminAuditEvent>,
) -> StoreResult<()> {
    if events.is_empty() {
        return transaction
            .rollback()
            .await
            .map_err(|source| postgres_unavailable("rollback empty mutation", source));
    }
    let version = i64::try_from(revision.get()).map_err(|source| {
        invalid("config revision exceeds PostgreSQL bigint").with_source(source)
    })?;
    for event in &mut events {
        event.config_revision = Some(version);
    }
    // 单个代理可能关联任意数量的账号。每条审计占 11 个绑定参数，PostgreSQL 每条语句最多 65535 个。
    for rows in events.chunks(65535 / 11) {
        insert_admin_audit_events(&mut *transaction, rows).await?;
    }
    transaction
        .commit()
        .await
        .map_err(|source| postgres_unavailable("commit batch mutation", source))
}

pub(super) async fn insert_admin_audit_events<'e>(
    executor: impl Executor<'e, Database = Postgres>,
    events: &[AdminAuditEvent],
) -> StoreResult<()> {
    if events.is_empty() {
        return Ok(());
    }
    for event in events {
        event.validate()?;
    }
    let mut sql = QueryBuilder::<Postgres>::new(
        "insert into admin_audit_events (
            id, actor_kind, actor_admin_user_id, actor_ref, admin_request_id,
            action, entity_kind, entity_ref, config_revision, changed_fields, created_at
         ) ",
    );
    sql.push_values(events, |mut row, event| {
        row.push_bind(&event.id)
            .push_bind(event.actor_kind.as_str())
            .push_bind(&event.actor_admin_user_id)
            .push_bind(&event.actor_ref)
            .push_bind(&event.admin_request_id)
            .push_bind(&event.action)
            .push_bind(&event.entity_kind)
            .push_bind(&event.entity_ref)
            .push_bind(event.config_revision)
            .push_bind(&event.changed_fields)
            .push_bind(event.created_at);
    });
    sql.build()
        .persistent(events.len() == 1)
        .execute(executor)
        .await
        .map_err(|source| postgres_unavailable("append admin audit event", source))?;
    Ok(())
}

fn invalid(message: &str) -> StoreError {
    StoreError::InvalidData {
        source: None,
        entity: ENTITY,
        message: message.to_owned(),
    }
}
