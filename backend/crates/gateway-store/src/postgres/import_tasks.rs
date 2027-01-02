//! 账号导入进度的短事务，按数据库时钟核对持有者、代次和交换结果

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use gateway_admin::{
    model::{AdminError, import_tasks::ImportTaskClaim},
    ports::import_tasks::{ImportTaskEdit, ImportTaskRecord, ImportTaskScope, ImportTaskStore},
};
use sqlx::{PgPool, Postgres, Row as _, Transaction, types::Json};

use crate::{ConflictKind, StoreError, StoreResult, postgres_unavailable};

pub struct PgImportTaskStore(pub PgPool);

fn unavailable(source: sqlx::Error) -> AdminError {
    AdminError::from(gateway_admin::model::problem::CommonError::StorageUnavailable)
        .with_source(source)
}

impl ImportTaskStore for PgImportTaskStore {
    fn transact<'a>(
        &'a self,
        scope: ImportTaskScope,
        edit: &'a mut ImportTaskEdit<'_>,
    ) -> BoxFuture<'a, Result<(), AdminError>> {
        Box::pin(async move {
            let mut tx = self.0.begin().await.map_err(unavailable)?;
            // 准入与执行槽位在同一个小集合中串行分配，外部调用不持有事务
            sqlx::query("select pg_advisory_xact_lock(hashtextextended(current_schema(), 739221))")
                .execute(&mut *tx)
                .await
                .map_err(unavailable)?;
            let (retained, task_id) = match scope {
                ImportTaskScope::Retained => (true, None),
                ImportTaskScope::Active => (false, None),
                ImportTaskScope::Task(id) => (false, Some(id)),
            };
            sqlx::query("delete from account_import_tasks where finished_at <= clock_timestamp() - interval '1 hour'")
                .execute(&mut *tx).await.map_err(unavailable)?;
            let rows = sqlx::query(
                "select * from account_import_tasks
                where $1 or finished_at is null or task_id=$2 order by task_id for update",
            )
            .bind(retained)
            .bind(task_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(unavailable)?;
            let now: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
                .fetch_one(&mut *tx)
                .await
                .map_err(unavailable)?;
            let mut tasks = Vec::with_capacity(rows.len());
            for row in rows {
                tasks.push(ImportTaskRecord {
                    task_id: row.try_get("task_id").map_err(unavailable)?,
                    submission_id: row.try_get("submission_id").map_err(unavailable)?,
                    fingerprint: row
                        .try_get::<Vec<u8>, _>("fingerprint")
                        .map_err(unavailable)?
                        .try_into()
                        .map_err(|_| AdminError::internal("导入摘要无效"))?,
                    actor: row.try_get::<Json<_>, _>("actor").map_err(unavailable)?.0,
                    lease_owner: row.try_get("lease_owner").map_err(unavailable)?,
                    generation: row.try_get("execution_generation").map_err(unavailable)?,
                    lease_until: row.try_get("lease_until").map_err(unavailable)?,
                    created_at: row.try_get("created_at").map_err(unavailable)?,
                    finished_at: row.try_get("finished_at").map_err(unavailable)?,
                    stop_requested: row.try_get("stop_requested").map_err(unavailable)?,
                    items: row.try_get::<Json<_>, _>("items").map_err(unavailable)?.0,
                });
            }
            let previous = tasks.clone();
            edit(&mut tasks, now)?;
            for task in tasks {
                if let Some(old) = previous.iter().find(|old| old.task_id == task.task_id) {
                    if old == &task {
                        continue;
                    }
                    let result = sqlx::query(
                        "update account_import_tasks set lease_until=$1, execution_generation=$2, finished_at=$3,
                          stop_requested=$4, items=$5
                         where task_id=$6 and lease_owner=$7 and execution_generation=$8 and finished_at is null
                           and (case when $2=$8 then lease_until > clock_timestamp()
                                  else $2=$8+1 and lease_until <= clock_timestamp() and $3 is not null end)")
                        .bind(task.lease_until).bind(task.generation).bind(task.finished_at)
                        .bind(task.stop_requested).bind(Json(task.items)).bind(task.task_id)
                        .bind(&task.lease_owner).bind(old.generation)
                        .execute(&mut *tx).await.map_err(unavailable)?;
                    if result.rows_affected() != 1 {
                        return Err(AdminError::from(
                            gateway_admin::model::problem::ImportError::LeaseExpired,
                        ));
                    }
                } else {
                    sqlx::query("insert into account_import_tasks
                        (task_id, submission_id, fingerprint, actor, lease_owner, execution_generation,
                        lease_until, created_at, stop_requested, items) values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
                        .bind(task.task_id).bind(task.submission_id).bind(task.fingerprint.as_slice())
                        .bind(Json(task.actor)).bind(task.lease_owner).bind(task.generation)
                        .bind(task.lease_until).bind(task.created_at).bind(task.stop_requested)
                        .bind(Json(task.items)).execute(&mut *tx).await.map_err(unavailable)?;
                }
            }
            tx.commit().await.map_err(unavailable)
        })
    }
}

/// 凭据与条目成功同事务确认，过期执行者必须回滚账号写入
pub(super) async fn commit_item(
    tx: &mut Transaction<'_, Postgres>,
    claim: &ImportTaskClaim,
    accounts: &[String],
) -> StoreResult<()> {
    let updated = sqlx::query(
        "update account_import_tasks set
          items=jsonb_set(items, array[$4::int::text],
              (items -> $4::int) || jsonb_build_object('status','succeeded','account_ids',$5::text[])),
          finished_at=case when not exists (
              select 1 from jsonb_array_elements(items) with ordinality as i(item,pos)
               where pos <> $4::int + 1 and item->>'status' in ('pending','running'))
            then clock_timestamp() end
         where task_id=$1 and lease_owner=$2 and execution_generation=$3
           and lease_until > clock_timestamp() and finished_at is null
           and items -> $4::int ->> 'status' = 'running'",
    )
    .bind(claim.task_id).bind(&claim.owner).bind(claim.generation).bind(claim.index as i32)
    .bind(accounts).execute(&mut **tx).await.map_err(|error| postgres_unavailable("commit account import progress", error))?;
    if updated.rows_affected() != 1 {
        return Err(StoreError::Conflict {
            entity: "account import task",
            id: claim.task_id.to_string(),
            kind: ConflictKind::StaleRevision,
            source: None,
        });
    }
    Ok(())
}
