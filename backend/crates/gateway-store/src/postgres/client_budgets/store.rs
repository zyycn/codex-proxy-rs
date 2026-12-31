//! 读取 Key 预算快照，并按 Key 幂等累计已取得的 USD 费用

use gateway_admin::model::audit::MutationAuditOperation;
use std::{collections::BTreeMap, sync::LazyLock, time::Duration};

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use gateway_admin::model::{
    MutationContext,
    client_keys::{ClientKeyBudgetMutationOrigin, ResetClientKeyBudget},
};
use gateway_admin::ports::store::AdminStoreResult;
use gateway_core::{
    engine::{
        ModelRequestId,
        budget::{
            ClientBudgetCharge, ClientBudgetError, ClientBudgetLimits, ClientBudgetPort,
            ClientBudgetRegistration, ClientBudgetStatus, ClientBudgetWindow,
        },
    },
    error::{GatewayError, GatewayErrorKind},
    metering::Decimal,
    policy::ClientApiKeyId,
    routing::ConfigRevision,
};
use sqlx::{PgPool, Postgres, Row, Transaction, postgres::PgRow};

use super::journal::{Completion, Registration};
use crate::{StoreError, StoreResult, mutation_audit, postgres_unavailable};

pub(in crate::postgres) async fn reset_client_key_budget(
    pool: &PgPool,
    command: ResetClientKeyBudget,
    origin: ClientKeyBudgetMutationOrigin,
    context: &MutationContext,
) -> AdminStoreResult<()> {
    let mut tx = match &origin {
        ClientKeyBudgetMutationOrigin::Admin => pool.begin().await.map_err(|source| {
            crate::admin_store_error(
                "client API key budget",
                postgres_unavailable("begin budget reset", source),
            )
        })?,
        ClientKeyBudgetMutationOrigin::Plugin(owner) => {
            crate::postgres::plugins::begin_plugin_mutation(pool, owner).await?
        }
    };
    reset_client_key_budget_in_transaction(&mut tx, &command, &origin, context)
        .await
        .map_err(|error| crate::admin_store_error("client API key budget", error))?;
    tx.commit().await.map_err(|source| {
        crate::admin_store_error(
            "client API key budget",
            postgres_unavailable("commit budget reset", source),
        )
    })
}

async fn reset_client_key_budget_in_transaction(
    tx: &mut Transaction<'_, Postgres>,
    command: &ResetClientKeyBudget,
    origin: &ClientKeyBudgetMutationOrigin,
    context: &MutationContext,
) -> StoreResult<()> {
    // 与准入、结算共用 Key 行锁，重置边界必须在取得锁之后确定
    let exists =
        sqlx::query_scalar::<_, String>("select id from client_api_keys where id = $1 for update")
            .bind(command.id.as_str())
            .fetch_optional(&mut **tx)
            .await
            .map_err(|source| postgres_unavailable("lock budget reset key", source))?;
    if exists.is_none() {
        return Err(StoreError::NotFound {
            source: None,
            entity: "client API key",
            id: command.id.as_str().to_owned(),
        });
    }
    let reset_at = Utc::now();
    let (daily_end, weekly_end) = command.window_ends(origin, reset_at);
    // 首次建账时未选周期保持未开启，已有账本只更新所选周期
    sqlx::query(
        "insert into client_api_key_budget_windows
        (client_api_key_id,daily_start,daily_end,weekly_start,weekly_end,revision)
        values ($1,$2,coalesce($3::timestamptz,$2),$2,coalesce($4::timestamptz,$2),1)
        on conflict (client_api_key_id) do update set
        daily_used_usd = case when $3 is not null then 0 else client_api_key_budget_windows.daily_used_usd end,
        daily_start = case when $3 is not null then $2 else client_api_key_budget_windows.daily_start end,
        daily_end = case when $3 is not null then excluded.daily_end else client_api_key_budget_windows.daily_end end,
        weekly_used_usd = case when $4 is not null then 0 else client_api_key_budget_windows.weekly_used_usd end,
        weekly_start = case when $4 is not null then $2 else client_api_key_budget_windows.weekly_start end,
        weekly_end = case when $4 is not null then excluded.weekly_end else client_api_key_budget_windows.weekly_end end,
        daily_explicit=case when $3 is not null then false else client_api_key_budget_windows.daily_explicit end,
        weekly_explicit=case when $4 is not null then false else client_api_key_budget_windows.weekly_explicit end,
        revision=client_api_key_budget_windows.revision+1, last_operation_request=null",
    )
    .bind(command.id.as_str())
    .bind(reset_at)
    .bind(daily_end)
    .bind(weekly_end)
    .execute(&mut **tx)
    .await
    .map_err(|source| postgres_unavailable("reset client budget", source))?;
    let mut fields = Vec::new();
    if daily_end.is_some() {
        fields.extend([
            "daily_used_usd".to_owned(),
            "daily_start".to_owned(),
            "daily_end".to_owned(),
        ]);
    }
    if weekly_end.is_some() {
        fields.extend([
            "weekly_used_usd".to_owned(),
            "weekly_start".to_owned(),
            "weekly_end".to_owned(),
        ]);
    }
    crate::postgres::append_admin_audit_event_in_transaction(
        tx,
        mutation_audit(
            context,
            MutationAuditOperation::ClientApiKeyResetBudget,
            command.id.as_str(),
            fields,
        ),
        None,
    )
    .await?;
    Ok(())
}

// 按同一快照的有效窗口聚合，结算积压时也只传回两项合计
// 部署时区仍由 Rust 解释，不能用固定秒数或数据库会话时区替代自然日
pub(super) const BUDGET_SNAPSHOT: &str = "select k.enabled, k.starts_at, k.expires_at, k.daily_limit_usd::text, k.weekly_limit_usd::text,
    w.daily_start, w.daily_end, w.weekly_start, w.weekly_end,
    coalesce(w.daily_explicit,false) as daily_explicit,
    coalesce(w.weekly_explicit,false) as weekly_explicit,
    b.day_start, b.day_end, b.week_start, b.week_end,
    ((case when w.daily_end > $4 then w.daily_used_usd else 0 end) + coalesce(p.daily, 0))::text as daily_used,
    ((case when w.weekly_end > $4 then w.weekly_used_usd else 0 end) + coalesce(p.weekly, 0))::text as weekly_used,
    case when k.daily_limit_usd = 0 and k.weekly_limit_usd = 0 then array[]::text[]
        else array(select request_id from client_api_key_charge_events where request_id = any($2))
    end as persisted
 from client_api_keys k left join client_api_key_budget_windows w on w.client_api_key_id = k.id
 cross join lateral (
    select
        case when w.daily_end > $4 then w.daily_start else greatest($5, w.daily_end, w.daily_start) end as day_start,
        case when w.daily_end > $4 then w.daily_end else $6 end as day_end,
        case when w.weekly_end > $4 then w.weekly_start else greatest($5, w.weekly_end, w.weekly_start) end as week_start,
        case when w.weekly_end > $4 then w.weekly_end else $7 end as week_end
 ) b
 left join lateral (
    select sum(amount_usd) filter (where completed_at >= b.day_start and completed_at < b.day_end) as daily,
           sum(amount_usd) filter (where completed_at >= b.week_start and completed_at < b.week_end) as weekly
    from client_api_key_pending_charges
    where $3 and (k.daily_limit_usd > 0 or k.weekly_limit_usd > 0)
        and client_api_key_id = k.id and completed_at >= least(b.day_start, b.week_start)
        and request_id <> all($2)
 ) p on true
 where k.id = $1";

// 仅集群入队前读取持久版本，发送前的登记由写入语句独立校验版本
static ADMISSION_SNAPSHOT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "select b.*, (select config_revision from runtime_settings where id = 1) as config_revision
         from ({BUDGET_SNAPSHOT}) b"
    )
});

pub struct PgClientBudgetStore {
    reads: crate::postgres::admission_reads::AdmissionReads,
    timezone: gateway_core::time::DeploymentTimeZone,
    pub(super) pool: PgPool,
    pub(super) journal: Option<super::journal::ChargeRegistry>,
}

impl PgClientBudgetStore {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            reads: Default::default(),
            timezone: Default::default(),
            pool,
            journal: None,
        }
    }

    #[must_use]
    pub fn with_timezone(mut self, timezone: gateway_core::time::DeploymentTimeZone) -> Self {
        self.timezone = timezone;
        self
    }

    #[must_use]
    pub fn with_cluster_instance(mut self, instance_id: Option<&str>) -> Self {
        self.journal = instance_id.map(super::journal::ChargeRegistry::new);
        self
    }

    pub(super) async fn admit_with_pending(
        &self,
        key_id: ClientApiKeyId,
        pending: &[ClientBudgetCharge],
        revision: ConfigRevision,
        timeout: Option<Duration>,
    ) -> Result<Option<ConfigRevision>, GatewayError> {
        let (row, _) = self
            .check_budget(&key_id, pending, revision, None, timeout)
            .await?;
        if self.journal.is_none() {
            return Ok(None);
        }
        let revision: i64 = row
            .try_get("config_revision")
            .map_err(|source| unavailable().with_source(source))?;
        let revision =
            u64::try_from(revision).map_err(|source| unavailable().with_source(source))?;
        ConfigRevision::new(revision)
            .map(Some)
            .map_err(|source| unavailable().with_source(source))
    }

    pub(super) async fn register_with_pending(
        &self,
        key_id: ClientApiKeyId,
        pending: &[ClientBudgetCharge],
        request_id: ModelRequestId,
        revision: ConfigRevision,
        timeout: Option<Duration>,
    ) -> Result<ClientBudgetRegistration, GatewayError> {
        let registration = self
            .journal
            .as_ref()
            .map(|registry| Registration::new(registry, request_id, revision))
            .transpose()?;
        // 分步登记时，预算复核与持久登记分别计时
        let (row, limits) = self
            .check_budget(&key_id, pending, revision, registration.as_ref(), timeout)
            .await?;
        let journal = match registration {
            Some(registration) => Some(
                wait_for_budget(
                    timeout,
                    registration.finish(&self.pool, &key_id, row.get("registered")),
                )
                .await?,
            ),
            None => None,
        };
        Ok(ClientBudgetRegistration {
            journal,
            requires_pricing: limits.is_limited(),
        })
    }

    async fn check_budget(
        &self,
        key_id: &ClientApiKeyId,
        pending: &[ClientBudgetCharge],
        revision: ConfigRevision,
        registration: Option<&Registration<'_>>,
        timeout: Option<Duration>,
    ) -> Result<(PgRow, ClientBudgetLimits), GatewayError> {
        let started = tokio::time::Instant::now();
        // 终结事实和窗口事务之间可能失联，必须在同一快照中读取两者
        // 本机重试队列内的请求由下方按原 ID 去重，避免同一费用叠加两次
        // 普通准入只读，不等待后台结算持有的 Key 行锁
        let ids = pending
            .iter()
            .map(|charge| charge.request_id.as_str())
            .collect::<Vec<_>>();
        let now = Utc::now();
        let query = sqlx::query(match registration {
            Some(_) => Registration::snapshot_sql(),
            None if self.journal.is_some() => ADMISSION_SNAPSHOT.as_str(),
            None => BUDGET_SNAPSHOT,
        })
        .bind(key_id.as_str())
        .bind(ids)
        .bind(self.journal.is_some())
        .bind(now)
        .bind(self.timezone.day_start(now).ok_or_else(unavailable)?)
        .bind(self.timezone.days_after(now, 1))
        .bind(self.timezone.days_after(now, 7));
        let query = match registration {
            Some(registration) => registration.bind(query),
            None => query,
        };
        let read = async {
            let mut connection =
                crate::timing::observe("pg_budget_acquire", self.pool.acquire()).await?;
            let operation = if registration.is_some() {
                "pg_budget_register"
            } else {
                "pg_budget_check"
            };
            let query = Registration::write(registration, query.fetch_optional(&mut *connection));
            crate::timing::observe(operation, query).await
        };
        let row = match timeout {
            Some(timeout) => self
                .reads
                .run(timeout, read)
                .await
                .map_err(|source| unavailable().with_source(source))?,
            None => read.await,
        }
        .map_err(|source| unavailable().with_source(source))?;
        let row = row.ok_or_else(|| {
            GatewayError::new(
                GatewayErrorKind::Unauthorized,
                "Client API key no longer exists.",
            )
        })?;
        if !row.get::<bool, _>("enabled") {
            return Err(GatewayError::new(
                GatewayErrorKind::PolicyDenied,
                "Client API key is disabled.",
            ));
        }
        let validity = gateway_core::policy::ClientKeyValidity {
            starts_at: row.get("starts_at"),
            expires_at: row.get("expires_at"),
        };
        if !validity.is_active() {
            return Err(GatewayError::new(
                GatewayErrorKind::PolicyDenied,
                "Client API key is outside its validity period.",
            ));
        }
        let parse = |field: &str| -> Result<Decimal, GatewayError> {
            row.get::<String, _>(field)
                .parse()
                .map_err(|source| unavailable().with_source(source))
        };
        let limits = ClientBudgetLimits {
            daily_usd: parse("daily_limit_usd")?,
            weekly_usd: parse("weekly_limit_usd")?,
        };
        let daily_window = stored_window(&row, "daily_start", "daily_end", "daily_explicit");
        let weekly_window = stored_window(&row, "weekly_start", "weekly_end", "weekly_explicit");
        if [daily_window, weekly_window]
            .into_iter()
            .flatten()
            .any(|w| w.inactive_at(now.into()))
        {
            return Err(GatewayError::new(
                GatewayErrorKind::BudgetExhausted,
                "No active spending window.",
            )
            .with_client_code("key_budget_window_inactive"));
        }
        let open_daily = daily_window.is_none_or(|w| w.end <= std::time::SystemTime::from(now));
        let open_weekly = weekly_window.is_none_or(|w| w.end <= std::time::SystemTime::from(now));
        if limits.is_limited() {
            let daily_start = row.get::<DateTime<Utc>, _>("day_start");
            let daily_end = row
                .get::<Option<DateTime<Utc>>, _>("day_end")
                .ok_or_else(unavailable)?;
            let weekly_start = row.get::<DateTime<Utc>, _>("week_start");
            let weekly_end = row
                .get::<Option<DateTime<Utc>>, _>("week_end")
                .ok_or_else(unavailable)?;
            let mut daily = parse("daily_used")?;
            let mut weekly = parse("weekly_used")?;
            let persisted = row
                .get::<Vec<String>, _>("persisted")
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>();
            for charge in pending {
                if persisted.contains(charge.request_id.as_str()) {
                    continue;
                }
                let completed_at = DateTime::<Utc>::from(charge.completed_at);
                if completed_at >= daily_start && completed_at < daily_end {
                    daily = daily
                        .checked_add(charge.amount_usd)
                        .ok_or_else(unavailable)?;
                }
                if completed_at >= weekly_start && completed_at < weekly_end {
                    weekly = weekly
                        .checked_add(charge.amount_usd)
                        .ok_or_else(unavailable)?;
                }
            }
            let access = limits.access(daily, weekly);
            if !access.allowed() {
                let (reset, code, message) = if access.weekly_limit_reached {
                    (
                        weekly_end,
                        "key_weekly_budget_exceeded",
                        "Weekly spending limit reached.",
                    )
                } else {
                    (
                        daily_end,
                        "key_daily_budget_exceeded",
                        "Daily spending limit reached.",
                    )
                };
                return Err(
                    GatewayError::new(GatewayErrorKind::BudgetExhausted, message)
                        .with_client_code(code)
                        .with_retry_after((reset - now).to_std().unwrap_or(Duration::from_secs(1))),
                );
            }
        }
        // 首次使用或窗口到期才写入；与重置、结算保持相同锁序
        if open_daily || open_weekly {
            // 只有该 Key 的开窗会等待行锁，沿用读预算的剩余时间，不能触发其他 Key 的过载保护
            let remaining = timeout.map(|limit| limit.saturating_sub(started.elapsed()));
            wait_for_budget(remaining, self.open_windows(key_id, revision, now)).await?;
        }
        Ok((row, limits))
    }

    async fn open_windows(
        &self,
        key_id: &ClientApiKeyId,
        revision: ConfigRevision,
        now: DateTime<Utc>,
    ) -> Result<(), GatewayError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|source| unavailable().with_source(source))?;
        sqlx::query("select id from client_api_keys where id = $1 for update")
            .bind(key_id.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|source| unavailable().with_source(source))?
            .ok_or_else(|| {
                GatewayError::new(
                    GatewayErrorKind::Unauthorized,
                    "Client API key no longer exists.",
                )
            })?;
        // 取得 Key 锁后再核对，防止排队期间过期的授权开启或重置费用窗口
        if self.journal.is_some() {
            let current: i64 =
                sqlx::query_scalar("select config_revision from runtime_settings where id = 1")
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(|source| unavailable().with_source(source))?;
            if u64::try_from(current).ok() != Some(revision.get()) {
                return Err(GatewayError::runtime_configuration_unavailable());
            }
        }
        advance_windows(&mut tx, key_id.as_str(), now, now, self.timezone)
            .await
            .map_err(|source| unavailable().with_source(source))?;
        tx.commit()
            .await
            .map_err(|source| unavailable().with_source(source))
    }

    pub(in crate::postgres) async fn settle_charges(
        &self,
        charges: &[ClientBudgetCharge],
    ) -> Result<(), ClientBudgetError> {
        let Some(first) = charges.first() else {
            return Ok(());
        };
        if let Some(registry) = &self.journal {
            // 各请求独立持久化终结事实，后续行锁或失败不能撤回已确认的费用
            let mut has_pending = false;
            for charge in charges {
                let completion = registry.record_completion(&self.pool, charge).await?;
                has_pending |= completion == Completion::Pending;
            }
            if !has_pending {
                return Ok(());
            }
        }
        self.commit_charges(first.key_id.as_str(), charges).await
    }

    pub(super) async fn commit_charges(
        &self,
        key: &str,
        charges: &[ClientBudgetCharge],
    ) -> Result<(), ClientBudgetError> {
        ChargeBatch::new(key, charges, self.journal.is_some())
            .commit(self)
            .await
    }
}

async fn wait_for_budget<T>(
    timeout: Option<Duration>,
    operation: impl Future<Output = Result<T, GatewayError>>,
) -> Result<T, GatewayError> {
    match timeout {
        Some(timeout) => tokio::time::timeout(timeout, operation)
            .await
            .map_err(|source| unavailable().with_source(source))?,
        None => operation.await,
    }
}

struct ChargeBatch<'a> {
    key: &'a str,
    ids: Vec<&'a str>,
    amounts: Vec<String>,
    times: Vec<DateTime<Utc>>,
    journal: bool,
}

impl<'a> ChargeBatch<'a> {
    fn new(key: &'a str, charges: &'a [ClientBudgetCharge], journal: bool) -> Self {
        Self {
            key,
            ids: charges
                .iter()
                .map(|charge| charge.request_id.as_str())
                .collect(),
            amounts: charges
                .iter()
                .map(|charge| charge.amount_usd.canonical())
                .collect(),
            times: charges
                .iter()
                .map(|charge| DateTime::<Utc>::from(charge.completed_at))
                .collect(),
            journal,
        }
    }

    async fn commit(&self, store: &PgClientBudgetStore) -> Result<(), ClientBudgetError> {
        self.write_ledger(store)
            .await
            .map_err(|source| ClientBudgetError(Some(source.into())))
    }

    async fn write_ledger(&self, store: &PgClientBudgetStore) -> Result<(), sqlx::Error> {
        // 普通窗口在一个隐式事务内完成，不在持有热门 Key 行锁时往返网关
        if self.post(&store.pool, false).await? {
            return Ok(());
        }

        // 首次建账、跨日或 Key 已删除时，重新按 Key、窗口顺序取锁并检查最新状态
        let mut tx = store.pool.begin().await?;
        let active = sqlx::query("select 1 from client_api_keys where id = $1 for update")
            .bind(self.key)
            .fetch_optional(&mut *tx)
            .await?;
        if active.is_none()
            && sqlx::query("select 1 from client_api_key_budget_windows where client_api_key_id = $1 for update")
                .bind(self.key)
                .fetch_optional(&mut *tx)
                .await?
                .is_none()
        {
            return Ok(());
        }
        // 重试已入账事件不能推动过期窗口
        let latest: Option<DateTime<Utc>> = sqlx::query_scalar(
            "select max(c.completed_at) from unnest($1::text[], $2::timestamptz[]) c(request_id, completed_at)
             where not exists (select from client_api_key_charge_events e where e.request_id = c.request_id)",
        )
        .bind(&self.ids)
        .bind(&self.times)
        .fetch_one(&mut *tx).await?;
        if let Some(latest) = latest {
            advance_windows(&mut tx, self.key, Utc::now(), latest, store.timezone).await?;
            if !self.post(&mut *tx, true).await? {
                return Err(sqlx::Error::Protocol(
                    "missing client budget window".to_owned(),
                ));
            }
        }
        tx.commit().await
    }

    async fn post<'e>(
        &self,
        executor: impl sqlx::PgExecutor<'e>,
        locked: bool,
    ) -> Result<bool, sqlx::Error> {
        // 先锁 Key，再用 FOR UPDATE 取得等待期间可能被重置的最新窗口边界
        // 没有可用窗口时不插事件；重试复用原请求 ID，只有本次新增事件参与累计
        sqlx::query_scalar(
            "with bounds as materialized (
                select daily_start, daily_end, weekly_start, weekly_end
                from client_api_key_budget_windows
                where client_api_key_id = $1 and ($7 or (
                    (daily_explicit or daily_end > $5)
                    and (weekly_explicit or weekly_end > $5)
                    and exists (select from client_api_keys where id = $1 for update)
                )) for update
            ), posted as (
                insert into client_api_key_charge_events (request_id, client_api_key_id, amount_usd, completed_at)
                select request_id, $1, amount::numeric, completed_at
                from unnest($2::text[], $3::text[], $4::timestamptz[]) as charges(request_id, amount, completed_at)
                where exists (select from bounds)
                on conflict (request_id) do nothing returning request_id, amount_usd, completed_at
            ), totals as (
                select coalesce(sum(e.amount_usd) filter (
                           where e.completed_at >= b.daily_start and e.completed_at < b.daily_end), 0) as daily,
                       coalesce(sum(e.amount_usd) filter (
                           where e.completed_at >= b.weekly_start and e.completed_at < b.weekly_end), 0) as weekly
                from posted e cross join bounds b
            ), applied as (
                update client_api_key_budget_windows w set
                    daily_used_usd = w.daily_used_usd + t.daily,
                    weekly_used_usd = w.weekly_used_usd + t.weekly
                from totals t where w.client_api_key_id = $1 and (t.daily > 0 or t.weekly > 0)
            ), retired as (
                delete from client_api_key_pending_charges p using posted e
                where $6 and p.client_api_key_id = $1 and p.request_id = e.request_id
                    and p.amount_usd = e.amount_usd and p.completed_at = e.completed_at
            )
            select exists (select from bounds)",
        ).bind(self.key).bind(&self.ids).bind(&self.amounts).bind(&self.times)
            .bind(Utc::now()).bind(self.journal).bind(locked)
            .fetch_one(executor).await
    }
}

impl ClientBudgetPort for PgClientBudgetStore {
    fn register(
        &self,
        key_id: ClientApiKeyId,
        request_id: ModelRequestId,
        revision: ConfigRevision,
    ) -> BoxFuture<'_, Result<ClientBudgetRegistration, GatewayError>> {
        Box::pin(self.register_with_pending(key_id, &[], request_id, revision, None))
    }

    fn admit(
        &self,
        key_id: ClientApiKeyId,
        revision: ConfigRevision,
    ) -> BoxFuture<'_, Result<Option<ConfigRevision>, GatewayError>> {
        Box::pin(self.admit_with_pending(key_id, &[], revision, None))
    }

    fn settle(&self, charge: ClientBudgetCharge) -> BoxFuture<'_, Result<(), ClientBudgetError>> {
        Box::pin(async move { self.settle_charges(std::slice::from_ref(&charge)).await })
    }
}

async fn advance_windows(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
    now: DateTime<Utc>,
    used_at: DateTime<Utc>,
    timezone: gateway_core::time::DeploymentTimeZone,
) -> Result<(), sqlx::Error> {
    // 已打开窗口不因部署时区变化清零；续接起点不能早于旧窗口末端或人工重置边界
    let day = timezone
        .day_start(now)
        .ok_or_else(|| sqlx::Error::Protocol("invalid budget day".to_owned()))?;
    let daily_end = timezone
        .days_after(now, 1)
        .ok_or_else(|| sqlx::Error::Protocol("invalid budget day end".to_owned()))?;
    let weekly_end = timezone
        .days_after(now, 7)
        .ok_or_else(|| sqlx::Error::Protocol("invalid budget week end".to_owned()))?;
    // 未滚动的窗口无需产生新元组与 WAL
    sqlx::query("insert into client_api_key_budget_windows
        (client_api_key_id, daily_start, daily_end, weekly_start, weekly_end)
        select $1, $4, $5, $4, $6
        on conflict (client_api_key_id) do update set
            daily_start = case when not client_api_key_budget_windows.daily_explicit and client_api_key_budget_windows.daily_end <= $2 and client_api_key_budget_windows.daily_start <= $3 then greatest(excluded.daily_start, client_api_key_budget_windows.daily_end, client_api_key_budget_windows.daily_start) else client_api_key_budget_windows.daily_start end,
            daily_end = case when not client_api_key_budget_windows.daily_explicit and client_api_key_budget_windows.daily_end <= $2 and client_api_key_budget_windows.daily_start <= $3 then excluded.daily_end else client_api_key_budget_windows.daily_end end,
            daily_used_usd = case when not client_api_key_budget_windows.daily_explicit and client_api_key_budget_windows.daily_end <= $2 and client_api_key_budget_windows.daily_start <= $3 then 0 else client_api_key_budget_windows.daily_used_usd end,
            weekly_start = case when not client_api_key_budget_windows.weekly_explicit and client_api_key_budget_windows.weekly_end <= $2 and client_api_key_budget_windows.weekly_start <= $3 then greatest(excluded.weekly_start, client_api_key_budget_windows.weekly_end, client_api_key_budget_windows.weekly_start) else client_api_key_budget_windows.weekly_start end,
            weekly_end = case when not client_api_key_budget_windows.weekly_explicit and client_api_key_budget_windows.weekly_end <= $2 and client_api_key_budget_windows.weekly_start <= $3 then excluded.weekly_end else client_api_key_budget_windows.weekly_end end,
            weekly_used_usd = case when not client_api_key_budget_windows.weekly_explicit and client_api_key_budget_windows.weekly_end <= $2 and client_api_key_budget_windows.weekly_start <= $3 then 0 else client_api_key_budget_windows.weekly_used_usd end
        where (not client_api_key_budget_windows.daily_explicit and client_api_key_budget_windows.daily_end <= $2 and client_api_key_budget_windows.daily_start <= $3)
            or (not client_api_key_budget_windows.weekly_explicit and client_api_key_budget_windows.weekly_end <= $2 and client_api_key_budget_windows.weekly_start <= $3)")
        .bind(key).bind(now).bind(used_at).bind(day).bind(daily_end).bind(weekly_end).execute(&mut **tx).await?;
    Ok(())
}

pub(in crate::postgres) async fn load_client_key_budgets(
    pool: &PgPool,
    records: &mut [crate::postgres::ClientApiKeyRecord],
) -> StoreResult<()> {
    if records.is_empty() {
        return Ok(());
    }
    let ids = records
        .iter()
        .map(|record| record.id.as_str())
        .collect::<Vec<_>>();
    let mut budgets = read_client_key_budgets(pool, &ids).await?;
    for record in records {
        record.budget =
            budgets
                .remove(&record.id)
                .ok_or_else(|| crate::StoreError::Unavailable {
                    backend: crate::StoreBackend::PostgreSql,
                    message: "load client budget policy".to_owned(),
                    source: None,
                })?;
    }
    Ok(())
}

pub(in crate::postgres) async fn read_client_key_budgets(
    pool: &PgPool,
    ids: &[&str],
) -> StoreResult<BTreeMap<String, ClientBudgetStatus>> {
    // 起止相等是重置后的未开启窗口，不能因应用时钟领先数据库而投影为活跃预算
    let rows = sqlx::query(
        "select k.id, k.daily_limit_usd::text, k.weekly_limit_usd::text,
        w.daily_start, w.daily_end, w.daily_explicit, w.weekly_start, w.weekly_end, w.weekly_explicit,
        w.daily_used_usd::text as daily_used, w.weekly_used_usd::text as weekly_used
        from client_api_keys k left join client_api_key_budget_windows w on w.client_api_key_id = k.id
        where k.id = any($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await
    .map_err(|source| postgres_unavailable("load client budgets", source))?;
    let mut budgets = BTreeMap::new();
    let now = std::time::SystemTime::now();
    for row in rows {
        let daily_window = stored_window(&row, "daily_start", "daily_end", "daily_explicit")
            .filter(|w| w.explicit || now < w.end);
        let weekly_window = stored_window(&row, "weekly_start", "weekly_end", "weekly_explicit")
            .filter(|w| w.explicit || now < w.end);
        let parse = |field| -> StoreResult<Decimal> {
            row.get::<String, _>(field)
                .parse()
                .map_err(|source| postgres_unavailable("decode client budget", source))
        };
        budgets.insert(
            row.get::<String, _>("id"),
            ClientBudgetStatus {
                limits: ClientBudgetLimits {
                    daily_usd: parse("daily_limit_usd")?,
                    weekly_usd: parse("weekly_limit_usd")?,
                },
                daily_used_usd: if daily_window.is_some_and(|w| w.visible_at(now)) {
                    parse("daily_used")?
                } else {
                    Decimal::ZERO
                },
                weekly_used_usd: if weekly_window.is_some_and(|w| w.visible_at(now)) {
                    parse("weekly_used")?
                } else {
                    Decimal::ZERO
                },
                daily_window,
                weekly_window,
            },
        );
    }
    Ok(budgets)
}

pub(in crate::postgres) fn stored_window(
    row: &PgRow,
    start: &str,
    end: &str,
    explicit: &str,
) -> Option<ClientBudgetWindow> {
    Some(ClientBudgetWindow {
        start: row.get::<Option<DateTime<Utc>>, _>(start)?.into(),
        end: row.get::<DateTime<Utc>, _>(end).into(),
        explicit: row.get(explicit),
    })
}

pub(in crate::postgres) fn unavailable() -> GatewayError {
    GatewayError::new(
        GatewayErrorKind::ProviderInfrastructureUnavailable,
        "Client budget service is temporarily unavailable.",
    )
    .with_client_code("key_budget_unavailable")
}
