//! 集群计费登记、逐次费用与按请求 ID 恢复终结事务

use std::{
    collections::BTreeMap,
    num::NonZeroU32,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use gateway_core::{
    engine::{
        ModelRequestId,
        budget::{ClientBudgetCharge, ClientBudgetError, ClientChargeJournal},
    },
    error::GatewayError,
    metering::Decimal,
    policy::ClientApiKeyId,
    routing::ConfigRevision,
    task::{DaemonTask, WorkerDaemonContext, WorkerTaskError},
};
use sqlx::PgPool;

use super::{ADMISSION_TIMEOUT, PgClientBudgetStore, WRITE_BATCH_SIZE, store::unavailable};

const RECONCILE_INTERVAL: Duration = Duration::from_secs(10);
const LEASE_TTL: Duration = RECONCILE_INTERVAL.saturating_mul(3);

// 重试队列有独立的故障退避，个别结算失败不能阻塞其他流式请求续期
pub(super) struct ChargeMaintenance {
    pub(super) store: Arc<PgClientBudgetStore>,
    pub(super) recover_expired: bool,
}

impl ChargeMaintenance {
    async fn reconcile(&self) -> Result<(), ClientBudgetError> {
        let Some(registry) = &self.store.journal else {
            return Ok(());
        };
        registry.renew_active(&self.store.pool).await?;
        if self.recover_expired {
            self.store.recover_expired().await?;
        }
        Ok(())
    }
}

impl DaemonTask for ChargeMaintenance {
    fn run(&self, context: WorkerDaemonContext) -> BoxFuture<'_, Result<(), WorkerTaskError>> {
        Box::pin(async move {
            let mut interval = tokio::time::interval(RECONCILE_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    () = context.cancellation().cancelled() => return Ok(()),
                    _ = interval.tick() => {}
                }
                let Some(result) = context
                    .cancellation()
                    .run_until_cancelled(tokio::time::timeout(
                        RECONCILE_INTERVAL / 2,
                        self.reconcile(),
                    ))
                    .await
                else {
                    return Ok(());
                };
                match result {
                    Ok(Ok(())) => context.succeeded(),
                    Ok(Err(error)) => {
                        tracing::warn!(operation = "reconcile_client_budget", %error, "费用对账未完成")
                    }
                    Err(_) => tracing::warn!(operation = "reconcile_client_budget", "费用对账超时"),
                }
            }
        })
    }
}

pub(super) struct ChargeRegistry {
    pub(super) batches: super::commit::CommitBatches,
    instance: Arc<str>,
    active: Mutex<BTreeMap<ModelRequestId, Weak<Journal>>>,
}

struct Journal {
    pool: PgPool,
    instance: Arc<str>,
    request_id: ModelRequestId,
    revision: i64,
}

impl std::fmt::Debug for Journal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Journal")
            .field("request_id", &self.request_id)
            .finish_non_exhaustive()
    }
}

impl ChargeRegistry {
    pub(super) fn new(instance: &str) -> Self {
        Self {
            instance: Arc::from(instance),
            active: Mutex::default(),
            batches: Default::default(),
        }
    }

    pub(super) async fn register(
        &self,
        pool: &PgPool,
        key: &ClientApiKeyId,
        request_id: ModelRequestId,
        revision: ConfigRevision,
    ) -> Result<Arc<dyn ClientChargeJournal>, GatewayError> {
        let revision = i64::try_from(revision.get()).map_err(|_| unavailable())?;
        // 旧请求不能重新取得发送资格，登记失败或提交结果不明时均拒绝发送
        let result = sqlx::query(
            "insert into client_api_key_pending_charges
                (request_id, client_api_key_id, instance_id, config_revision, lease_until)
             select $1, $2, $3, $4, clock_timestamp() + $5 * interval '1 second'
             from runtime_settings where id = 1 and config_revision = $4
             and not exists(select from client_api_key_charge_events where request_id = $1)
             on conflict (request_id) do nothing",
        )
        .bind(request_id.as_str())
        .bind(key.as_str())
        .bind(self.instance.as_ref())
        .bind(revision)
        .bind(LEASE_TTL.as_secs_f64())
        .execute(pool)
        .await
        .map_err(|source| unavailable().with_source(source))?;
        if result.rows_affected() != 1 {
            return Err(unavailable());
        }
        let journal = Arc::new(Journal {
            pool: pool.clone(),
            instance: self.instance.clone(),
            request_id: request_id.clone(),
            revision,
        });
        self.active
            .lock()
            .map_err(|_| unavailable())?
            .insert(request_id, Arc::downgrade(&journal));
        Ok(journal)
    }

    // 先固定终结事实，进程在账本事务提交前失联时，任意实例都能沿用原时间和金额重试
    pub(super) async fn record_completion(
        &self,
        pool: &PgPool,
        charge: &ClientBudgetCharge,
    ) -> Result<(), ClientBudgetError> {
        let completed_at = DateTime::<Utc>::from(charge.completed_at);
        let amount = charge.amount_usd.canonical();
        let result = sqlx::query(
            "update client_api_key_pending_charges
             set amount_usd = $4::text::numeric, completed_at = $5, needs_review = false
             where request_id = $1 and client_api_key_id = $2 and instance_id = $3
               and (completed_at is null or
                    (completed_at = $5 and amount_usd = $4::text::numeric))",
        )
        .bind(charge.request_id.as_str())
        .bind(charge.key_id.as_str())
        .bind(self.instance.as_ref())
        .bind(&amount)
        .bind(completed_at)
        .execute(pool)
        .await
        .map_err(db_error)?;
        if result.rows_affected() == 0 {
            // 先前提交已生效但客户端未收到确认，必须按同一身份核对
            sqlx::query(
                "select 1 from client_api_key_charge_events
                 where request_id = $1 and client_api_key_id = $2
                   and amount_usd = $3::text::numeric and completed_at = $4",
            )
            .bind(charge.request_id.as_str())
            .bind(charge.key_id.as_str())
            .bind(amount)
            .bind(completed_at)
            .fetch_one(pool)
            .await
            .map_err(db_error)?;
        }
        Ok(())
    }

    async fn renew_active(&self, pool: &PgPool) -> Result<(), ClientBudgetError> {
        self.batches.prune()?;
        let ids = {
            let mut active = self.active.lock().map_err(|_| ClientBudgetError(None))?;
            active.retain(|_, request| request.strong_count() > 0);
            active
                .keys()
                .map(|id| id.as_str().to_owned())
                .collect::<Vec<_>>()
        };
        if !ids.is_empty() {
            sqlx::query(
                "update client_api_key_pending_charges
                 set lease_until = clock_timestamp() + $3 * interval '1 second'
                 where instance_id = $1 and request_id = any($2)
                   and completed_at is null and not needs_review
                   and lease_until > clock_timestamp()",
            )
            .bind(self.instance.as_ref())
            .bind(ids)
            .bind(LEASE_TTL.as_secs_f64())
            .execute(pool)
            .await
            .map_err(db_error)?;
        }
        Ok(())
    }
}

impl PgClientBudgetStore {
    async fn recover_expired(&self) -> Result<(), ClientBudgetError> {
        // 仅有尝试事实时，无法推断最终金额和完成时间，保留给核账
        sqlx::query(
            "with expired as (
                select request_id from client_api_key_pending_charges
                where completed_at is null and not needs_review and lease_until <= now()
                for update skip locked
             )
             update client_api_key_pending_charges p set needs_review = true
             from expired where expired.request_id = p.request_id",
        )
        .execute(&self.pool)
        .await
        .map_err(db_error)?;
        // 短期领取过期登记，多个恢复任务分担积压，领取者再次失联仍可按 ID 接管
        let completed = sqlx::query_as::<_, (String, String, String, DateTime<Utc>)>(
            "with due as (
                select request_id from client_api_key_pending_charges
                where completed_at is not null and lease_until <= now()
                order by lease_until, request_id limit $1 for update skip locked
             )
             update client_api_key_pending_charges p set lease_until = now() + $2 * interval '1 second'
             from due where due.request_id = p.request_id
             returning p.client_api_key_id, p.request_id, p.amount_usd::text, p.completed_at",
        )
        .bind(WRITE_BATCH_SIZE as i64)
        .bind(RECONCILE_INTERVAL.as_secs_f64())
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;
        let mut batches = BTreeMap::new();
        for (key, id, amount, completed_at) in completed {
            let charge = ClientBudgetCharge {
                key_id: ClientApiKeyId::new(key.as_str()).map_err(db_error)?,
                request_id: ModelRequestId::new(id).map_err(db_error)?,
                amount_usd: amount.parse().map_err(db_error)?,
                completed_at: completed_at.into(),
            };
            batches.entry(key).or_insert_with(Vec::new).push(charge);
        }
        let mut failure = None;
        for (key, charges) in batches {
            if let Err(error) = self.commit_charges(&key, &charges).await {
                // 沿用在线写入的批量事务，失败时仍给同批其他请求单独入账的机会
                if charges.len() > 1 {
                    for charge in charges {
                        if let Err(error) = self.commit_charges(&key, &[charge]).await {
                            failure.get_or_insert(error);
                        }
                    }
                    continue;
                }
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

impl Journal {
    async fn active(&self) -> Result<(), ClientBudgetError> {
        sqlx::query(
            "select 1 from client_api_key_pending_charges p
             join runtime_settings r on r.id = 1 and r.config_revision = p.config_revision
             where p.request_id = $1 and p.instance_id = $2 and p.config_revision = $3
               and p.completed_at is null and not p.needs_review and p.lease_until > clock_timestamp()",
        )
        .bind(self.request_id.as_str())
        .bind(self.instance.as_ref())
        .bind(self.revision)
        .fetch_one(&self.pool)
        .await.map_err(db_error)?;
        Ok(())
    }
}

impl ClientChargeJournal for Journal {
    fn begin_attempt(&self, index: NonZeroU32) -> BoxFuture<'_, Result<(), ClientBudgetError>> {
        Box::pin(async move {
            let operation = sqlx::query(
                "update client_api_key_pending_charges p
                 set attempts = jsonb_set(attempts, array[$4::text],
                    jsonb_build_object('observed_at', clock_timestamp()))
                 from runtime_settings r
                 where p.request_id = $1 and p.instance_id = $2 and p.config_revision = $3
                   and r.id = 1 and r.config_revision = p.config_revision
                   and p.completed_at is null and not p.needs_review and p.lease_until > clock_timestamp()
                   and p.attempts -> $4::text -> 'amount_usd' is null returning 1",
            )
            .bind(self.request_id.as_str())
            .bind(self.instance.as_ref())
            .bind(self.revision)
            .bind(index.to_string())
            .fetch_one(&self.pool);
            tokio::time::timeout(ADMISSION_TIMEOUT, operation)
                .await
                .map_err(db_error)?
                .map_err(db_error)?;
            Ok(())
        })
    }

    fn record_amount(
        &self,
        index: NonZeroU32,
        amount_usd: Decimal,
    ) -> BoxFuture<'_, Result<(), ClientBudgetError>> {
        Box::pin(async move {
            let operation = sqlx::query(
                "update client_api_key_pending_charges
                 set attempts = jsonb_set(attempts, array[$2::text],
                    jsonb_build_object('observed_at', clock_timestamp(), 'amount_usd', $4::text::numeric(20,10)))
                 where request_id = $1 and attempts ? $2 and instance_id = $3
                   and completed_at is null returning 1",
            )
            .bind(self.request_id.as_str())
            .bind(index.to_string())
            .bind(self.instance.as_ref())
            .bind(amount_usd.canonical())
            .fetch_one(&self.pool);
            tokio::time::timeout(ADMISSION_TIMEOUT, operation)
                .await
                .map_err(db_error)?
                .map_err(db_error)?;
            Ok(())
        })
    }

    fn verify_revision(&self) -> BoxFuture<'_, Result<(), ClientBudgetError>> {
        Box::pin(async move {
            tokio::time::timeout(ADMISSION_TIMEOUT, self.active())
                .await
                .map_err(db_error)?
        })
    }
}

fn db_error(source: impl Into<gateway_core::error::ErrorSource>) -> ClientBudgetError {
    ClientBudgetError(Some(source.into()))
}
