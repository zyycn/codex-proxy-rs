//! 每日班表、目录与调度快照的事务读取和写入

mod query;

use super::{append_admin_audit_event_in_transaction, bump_config_revision_in_transaction};
use crate::{StoreResult, admin_revision, admin_store_error, mutation_audit, postgres_unavailable};
use async_trait::async_trait;
use gateway_admin::{
    model::{
        MutationContext, Revision,
        account_schedules::{ScheduleAction, ScheduleChange, TargetKind},
        audit::MutationAuditOperation,
    },
    ports::{
        account_schedules::AccountScheduleStore,
        store::{AdminStoreError, AdminStoreErrorKind, AdminStoreResult},
    },
};
use gateway_core::account::duty::{AccountSchedules, DailyShift, SchedulePolicy};
use sqlx::{PgPool, Postgres, Transaction, types::Json};

pub(crate) struct PgScheduleStore(pub(crate) PgPool);
const ENTITY: &str = "account schedule";

pub(super) async fn load_schedules(
    tx: &mut Transaction<'_, Postgres>,
) -> StoreResult<AccountSchedules> {
    let Json(policy) = sqlx::query_scalar::<_, Json<SchedulePolicy>>(
        "select account_schedule_policy from runtime_settings where id=1",
    )
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| postgres_unavailable("load schedule policy", e))?;
    let rows = sqlx::query_as::<_, (Option<String>, Option<String>, Json<Vec<DailyShift>>)>(
        "select account_id, group_id, shifts from account_schedules",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| postgres_unavailable("load daily shifts", e))?;
    let mut schedules = AccountSchedules {
        policy,
        ..Default::default()
    };
    for (account, group, Json(shifts)) in rows {
        if let Some(id) = account {
            schedules.accounts.insert(id, shifts);
        } else if let Some(id) = group {
            schedules.groups.insert(id, shifts);
        }
    }
    Ok(schedules)
}

fn missing_target() -> AdminStoreError {
    AdminStoreError::new(
        AdminStoreErrorKind::StaleRevision,
        ENTITY,
        "排班对象不存在或不在可选目录中",
    )
}

fn database_error(source: sqlx::Error) -> AdminStoreError {
    if source
        .as_database_error()
        .is_some_and(|e| e.is_foreign_key_violation())
    {
        return missing_target().with_source(source);
    }
    admin_store_error(
        ENTITY,
        postgres_unavailable("account schedule storage", source),
    )
}

#[async_trait]
impl AccountScheduleStore for PgScheduleStore {
    async fn query(
        &self,
        query: &gateway_admin::model::account_schedules::ScheduleQuery,
    ) -> AdminStoreResult<gateway_admin::model::account_schedules::ScheduleList> {
        query::page(&self.0, query).await
    }

    async fn save(
        &self,
        change: ScheduleChange,
        context: &MutationContext,
    ) -> AdminStoreResult<Revision> {
        let mut tx = self.0.begin().await.map_err(database_error)?;
        let revision = bump_config_revision_in_transaction(&mut tx)
            .await
            .map_err(|e| admin_store_error(ENTITY, e))?;
        if revision.get() - 1 != change.revision {
            return Err(AdminStoreError::new(
                AdminStoreErrorKind::StaleRevision,
                ENTITY,
                "配置版本已更新，请重新打开排班表后再保存",
            ));
        }
        let mut fields = Vec::new();
        if let Some(policy) = change.policy {
            sqlx::query("update runtime_settings set account_schedule_policy=$1 where id=1")
                .bind(Json(policy))
                .execute(&mut *tx)
                .await
                .map_err(database_error)?;
            fields.push("policy".to_owned());
        }
        if change.clear {
            sqlx::query("delete from account_schedules")
                .execute(&mut *tx)
                .await
                .map_err(database_error)?;
        }
        if change.clear || !change.targets.is_empty() {
            fields.push("shifts".to_owned());
        }
        for kind in [TargetKind::Account, TargetKind::Group] {
            let mut remove = Vec::new();
            let mut set = serde_json::Map::new();
            for target in change.targets.iter().filter(|t| t.kind == kind) {
                match &target.action {
                    ScheduleAction::Remove => remove.push(&target.id),
                    ScheduleAction::Set(shifts) => {
                        set.insert(target.id.clone(), serde_json::json!(shifts));
                    }
                }
            }
            let (delete_sql, set_sql) = match kind {
                TargetKind::Account => (
                    "delete from account_schedules where account_id=any($1)",
                    "insert into account_schedules (account_id,shifts)
                     select a.id,d.value from jsonb_each($1) d join builtin_provider_accounts a on a.id=d.key
                     on conflict(account_id) do update set shifts=excluded.shifts",
                ),
                TargetKind::Group => (
                    "delete from account_schedules where group_id=any($1)",
                    "insert into account_schedules (group_id,shifts) select key,value from jsonb_each($1) on conflict(group_id) do update set shifts=excluded.shifts",
                ),
            };
            if !remove.is_empty() {
                sqlx::query(delete_sql)
                    .bind(remove)
                    .execute(&mut *tx)
                    .await
                    .map_err(database_error)?;
            }
            if !set.is_empty() {
                // 与草稿使用同一账号目录。任一目标不在目录内时整批回滚，不能静默跳过
                let expected = set.len() as u64;
                let result = sqlx::query(set_sql)
                    .bind(Json(set))
                    .execute(&mut *tx)
                    .await
                    .map_err(database_error)?;
                if result.rows_affected() != expected {
                    return Err(missing_target());
                }
            }
        }
        let audit = mutation_audit(
            context,
            MutationAuditOperation::AccountScheduleUpdate,
            "daily",
            fields,
        );
        append_admin_audit_event_in_transaction(&mut tx, audit, revision)
            .await
            .map_err(|e| admin_store_error(ENTITY, e))?;
        tx.commit().await.map_err(database_error)?;
        admin_revision(revision)
    }
}
