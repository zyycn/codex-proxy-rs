//! 分离 Store 调用耗时、数据库累计计数差值和锁等待采样

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool, Row};

use crate::Result;

pub(super) struct Recorder<'a> {
    pool: &'a PgPool,
    pub(super) results: Vec<Value>,
    dataset: &'a str,
    iterations: u32,
    observer: PgConnection,
    statements: bool,
}

impl<'a> Recorder<'a> {
    pub(super) async fn new(pool: &'a PgPool, dataset: &'a str, iterations: u32) -> Result<Self> {
        let mut observer = PgConnection::connect_with(&pool.connect_options()).await?;
        let statements: bool = sqlx::query_scalar(
            "select current_setting('is_superuser') = 'on'
                and exists (select from pg_settings
                    where name = 'shared_preload_libraries'
                      and 'pg_stat_statements' = any(string_to_array(replace(setting,' ',''), ',')))"
        )
            .fetch_one(&mut observer)
            .await?;
        if statements {
            // 采样连接不参与 SQL 计时，其他连接与数据库的统计设置保持原值
            sqlx::raw_sql(
                "create extension if not exists pg_stat_statements;
                           set pg_stat_statements.track = 'none'",
            )
            .execute(&mut observer)
            .await?;
        }
        Ok(Self {
            pool,
            results: Vec::new(),
            dataset,
            iterations,
            observer,
            statements,
        })
    }

    async fn statement_totals(&mut self) -> Result<Option<(f64, i64)>> {
        if !self.statements {
            return Ok(None);
        }
        Ok(sqlx::query_as(
            "select sum(total_exec_time), sum(wal_bytes)::bigint
               from pg_stat_statements(false)
              where toplevel and dbid = (select oid from pg_database where datname=current_database())
             having count(*) > 0"
        ).fetch_optional(&mut self.observer).await?)
    }

    async fn counters(&mut self) -> Result<Counters> {
        // 每个参与者均需在事务结束时发布统计，避免短场景跨过异步刷新窗口
        let mut held = Vec::new();
        for _ in 0..self.pool.size() {
            let mut connection = self.pool.acquire().await?;
            sqlx::query("select pg_stat_force_next_flush()")
                .execute(&mut *connection)
                .await?;
            held.push(connection);
        }
        let stats = sqlx::query(
            "select pg_wal_lsn_diff(pg_current_wal_insert_lsn(), '0/0')::bigint as wal,
             (select coalesce(sum(seq_tup_read),0)::bigint from pg_stat_user_tables) as seq,
             (select coalesce(sum(idx_tup_read),0)::bigint from pg_stat_user_indexes) as idx,
             (select coalesce(sum(heap_blks_hit + coalesce(idx_blks_hit,0)),0)::bigint from pg_statio_user_tables) as hits,
             (select coalesce(sum(heap_blks_read + coalesce(idx_blks_read,0)),0)::bigint from pg_statio_user_tables) as reads"
        ).fetch_one(&mut self.observer).await?;
        Ok(Counters {
            wal: stats.try_get("wal")?,
            seq: stats.try_get("seq")?,
            idx: stats.try_get("idx")?,
            hits: stats.try_get("hits")?,
            reads: stats.try_get("reads")?,
        })
    }

    pub(super) async fn measure<Fut, T, E>(
        &mut self,
        name: &str,
        operation: impl Fn(u32) -> Fut,
        check: impl Fn(T) -> Result<()>,
    ) -> Result<()>
    where
        Fut: Future<Output = std::result::Result<T, E>>,
        Box<dyn std::error::Error>: From<E>,
    {
        eprintln!("{} · {name}", self.dataset);
        check(operation(0).await?)?;
        let start = self.counters().await?;
        let sql_start = self.statement_totals().await?;
        let mut samples = Vec::with_capacity(self.iterations as usize);
        let mut peak = 0;
        let mut waits = 0;
        let mut polls = 0;
        let mut interval = tokio::time::interval(Duration::from_millis(10));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let workload = async {
            for i in 1..=self.iterations {
                let call = operation(i);
                let begin = Instant::now();
                let response = call.await?;
                samples.push(begin.elapsed().as_secs_f64() * 1000.0);
                check(response)?;
            }
            Result::Ok(())
        };
        let observe = async {
            loop {
                interval.tick().await;
                let (busy, waiting): (i64, i64) = sqlx::query_as(
                    "select count(*) filter (where state <> 'idle'),
                     count(*) filter (where wait_event_type = 'Lock') from pg_stat_activity
                     where datname = current_database() and pid <> pg_backend_pid() and backend_type = 'client backend'"
                ).fetch_one(&mut self.observer).await?;
                peak = peak.max(busy);
                waits += waiting;
                polls += 1;
            }
        };
        tokio::select! {
            result = workload => result?,
            result = observe => return result,
        }
        let statements = self.statement_totals().await?.zip(sql_start);
        let end = self.counters().await?;
        let mut sorted = samples.clone();
        sorted.sort_by(f64::total_cmp);
        let percentile = |pct: usize| sorted[(sorted.len() * pct).div_ceil(100) - 1];
        self.results.push(json!({
            "dataset": self.dataset, "scenario": name, "samples_ms": samples,
            "p50_ms": percentile(50), "p95_ms": percentile(95), "p99_ms": percentile(99),
            "sql_exec_ms": statements.map(|(end, start)| end.0 - start.0),
            "wal_bytes_sql": statements.map(|(end, start)| end.1 - start.1),
            "wal_bytes_cluster": end.wal - start.wal,
            "seq_tuples": end.seq - start.seq,
            "index_entries": end.idx - start.idx,
            "buffer_hits": end.hits - start.hits,
            "buffer_reads": end.reads - start.reads,
            "activity_polls": polls,
            "peak_busy_connections": (polls > 0).then_some(peak),
            "lock_wait_samples": (polls > 0).then_some(waits)
        }));
        Ok(())
    }
}

struct Counters {
    wal: i64,
    seq: i64,
    idx: i64,
    hits: i64,
    reads: i64,
}
