//! 集群计费登记、逐次费用与按请求 ID 恢复终结事务

use std::{
    collections::BTreeMap,
    num::NonZeroU32,
    sync::{Arc, LazyLock, Mutex, Weak},
    time::{Duration, Instant},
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
use sqlx::{PgPool, Postgres, postgres::PgArguments, query::Query};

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
    registrations: Mutex<Registrations>,
}

#[derive(PartialEq, Eq)]
pub(super) enum Completion {
    Pending,
    Posted,
}

#[derive(Default)]
struct Registrations {
    issued: BTreeMap<ModelRequestId, Weak<Journal>>,
    cancelled: BTreeMap<ModelRequestId, Instant>,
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

// 两种登记共用版本校验和请求 ID 防重，只有确实插入新行才能创建发送凭证
const INSERT_REGISTRATION: &str = "insert into client_api_key_pending_charges
    (request_id, client_api_key_id, instance_id, config_revision, lease_until)
    select c.request_id, c.key_id, c.instance_id, c.revision, clock_timestamp() + c.ttl * interval '1 second'
    from candidate c join runtime_settings r on r.id = 1 and r.config_revision = c.revision
    where not exists (select from client_api_key_charge_events where request_id = c.request_id)
    on conflict (request_id) do nothing returning 1";

pub(super) struct Registration<'a> {
    registry: &'a ChargeRegistry,
    request_id: ModelRequestId,
    revision: i64,
}

// SQL 在 Rust 放弃等待后仍可能提交。只记下没有交给 Core 的写入，不能凭缺少金额推断未发送
struct RegistrationWrite<'a>(Option<&'a Registration<'a>>);

impl Drop for RegistrationWrite<'_> {
    fn drop(&mut self) {
        let Some(registration) = self.0 else {
            return;
        };
        // 取消记录独立限量，不占用正常结算队列，超出后仍由常规过期核对接管
        if let Ok(mut tracked) = registration.registry.registrations.lock()
            && tracked.cancelled.len() < super::DEFAULT_PENDING_CAPACITY.get()
            && !tracked.issued.contains_key(&registration.request_id)
        {
            tracked
                .cancelled
                .insert(registration.request_id.clone(), Instant::now());
        }
    }
}

impl<'a> Registration<'a> {
    pub(super) fn new(
        registry: &'a ChargeRegistry,
        request_id: ModelRequestId,
        revision: ConfigRevision,
    ) -> Result<Self, GatewayError> {
        Ok(Self {
            registry,
            request_id,
            revision: i64::try_from(revision.get()).map_err(|_| unavailable())?,
        })
    }

    pub(super) fn snapshot_sql() -> &'static str {
        // 只在无需核算金额、检查有效期或开窗时同句登记，避免被拒请求留下未决费用
        // 无候选返回 NULL，已有候选却未插入表示版本或请求 ID 冲突，不能重试登记
        static SQL: LazyLock<String> = LazyLock::new(|| {
            let snapshot = super::store::BUDGET_SNAPSHOT;
            format!(
                "with budget as ({snapshot}), candidate as (
                    select $1::text as key_id, $8::text as request_id, $9::text as instance_id,
                           $10::bigint as revision, $11::float8 as ttl
                    from budget
                    where enabled and starts_at is null and expires_at is null
                        and daily_limit_usd::numeric = 0 and weekly_limit_usd::numeric = 0
                        and daily_start <= $4 and daily_end > $4
                        and weekly_start <= $4 and weekly_end > $4
                ), registered as ({INSERT_REGISTRATION})
                select budget.*, (select exists (select from registered) from candidate) as registered
                from budget"
            )
        });
        SQL.as_str()
    }

    pub(super) async fn write<T>(registration: Option<&Self>, query: impl Future<Output = T>) -> T {
        let mut guard = RegistrationWrite(registration);
        let result = query.await;
        guard.0 = None;
        result
    }

    pub(super) fn bind<'q>(
        &self,
        query: Query<'q, Postgres, PgArguments>,
    ) -> Query<'q, Postgres, PgArguments> {
        query
            .bind(self.request_id.as_str())
            .bind(self.registry.instance.as_ref())
            .bind(self.revision)
            .bind(LEASE_TTL.as_secs_f64())
    }

    pub(super) async fn finish(
        self,
        pool: &PgPool,
        key: &ClientApiKeyId,
        registered: Option<bool>,
    ) -> Result<Arc<dyn ClientChargeJournal>, GatewayError> {
        match registered {
            Some(false) => return Err(unavailable()),
            Some(true) => {}
            None => {
                static SQL: LazyLock<String> = LazyLock::new(|| {
                    format!(
                        "with candidate as (
                            select $1::text as key_id, $2::text as request_id, $3::text as instance_id,
                                   $4::bigint as revision, $5::float8 as ttl
                        ) {INSERT_REGISTRATION}"
                    )
                });
                let mut connection = pool
                    .acquire()
                    .await
                    .map_err(|source| unavailable().with_source(source))?;
                let query = self.bind(sqlx::query(SQL.as_str()).bind(key.as_str()));
                Self::write(Some(&self), query.fetch_one(&mut *connection))
                    .await
                    .map_err(|source| unavailable().with_source(source))?;
            }
        }
        let journal = Arc::new(Journal {
            pool: pool.clone(),
            instance: self.registry.instance.clone(),
            request_id: self.request_id.clone(),
            revision: self.revision,
        });
        let mut tracked = self
            .registry
            .registrations
            .lock()
            .map_err(|_| unavailable())?;
        tracked.cancelled.remove(&self.request_id);
        tracked
            .issued
            .insert(self.request_id, Arc::downgrade(&journal));
        Ok(journal)
    }
}

impl ChargeRegistry {
    pub(super) fn new(instance: &str) -> Self {
        Self {
            instance: Arc::from(instance),
            registrations: Mutex::default(),
            batches: Default::default(),
        }
    }

    // 先固定终结事实，进程在账本事务提交前失联时，任意实例都能沿用原时间和金额重试
    pub(super) async fn record_completion(
        &self,
        pool: &PgPool,
        charge: &ClientBudgetCharge,
    ) -> Result<Completion, ClientBudgetError> {
        let completed_at = DateTime::<Utc>::from(charge.completed_at);
        let amount = charge.amount_usd.canonical();
        let result = sqlx::query(
            "update client_api_key_pending_charges
             set amount_usd = $4::text::numeric, completed_at = $5, needs_review = false
             where request_id = $1 and client_api_key_id = $2 and instance_id = $3
               and completed_at is null",
        )
        .bind(charge.request_id.as_str())
        .bind(charge.key_id.as_str())
        .bind(self.instance.as_ref())
        .bind(&amount)
        .bind(completed_at)
        .execute(pool)
        .await
        .map_err(db_error)?;
        if result.rows_affected() == 1 {
            return Ok(Completion::Pending);
        }
        // 等待行锁期间其他实例可能已入账，换新快照同时核对事件和本机终结事实
        // 已确认入账的重试不再争用 Key 锁，仍待入账的重试也不重写终结行
        let posted: bool = sqlx::query_scalar(
            "select true from client_api_key_charge_events
             where request_id = $1 and client_api_key_id = $2
               and amount_usd = $4::text::numeric and completed_at = $5
             union all
             select false from client_api_key_pending_charges
             where request_id = $1 and client_api_key_id = $2 and instance_id = $3
               and amount_usd = $4::text::numeric and completed_at = $5",
        )
        .bind(charge.request_id.as_str())
        .bind(charge.key_id.as_str())
        .bind(self.instance.as_ref())
        .bind(amount)
        .bind(completed_at)
        .fetch_one(pool)
        .await
        .map_err(db_error)?;
        Ok(if posted {
            Completion::Posted
        } else {
            Completion::Pending
        })
    }

    async fn renew_active(&self, pool: &PgPool) -> Result<(), ClientBudgetError> {
        self.batches.prune()?;
        let (ids, cancelled) = {
            let mut tracked = self
                .registrations
                .lock()
                .map_err(|_| ClientBudgetError(None))?;
            tracked
                .issued
                .retain(|_, journal| journal.strong_count() > 0);
            let ids = tracked
                .issued
                .keys()
                .map(|id| id.as_str().to_owned())
                .collect::<Vec<_>>();
            let cancelled = tracked
                .cancelled
                .keys()
                .map(|id| id.as_str().to_owned())
                .collect::<Vec<_>>();
            // 对账可能先于原 SQL 提交，覆盖数据库允许的语句执行期
            tracked
                .cancelled
                .retain(|_, at| at.elapsed() < crate::POSTGRES_STATEMENT_TIMEOUT);
            (ids, cancelled)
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
        if !cancelled.is_empty() {
            sqlx::query(
                "with cancelled as (
                    select request_id from client_api_key_pending_charges
                    where instance_id = $1 and request_id = any($2)
                      and completed_at is null and not needs_review and attempts = '{}'::jsonb
                    for update skip locked
                 )
                 delete from client_api_key_pending_charges p using cancelled c
                 where p.request_id = c.request_id",
            )
            .bind(self.instance.as_ref())
            .bind(cancelled)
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
