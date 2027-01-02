//! 管理压测批次、并发客户端、速率计划和请求时限

mod args;
mod client;
mod report;

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use tokio::{
    task::JoinSet,
    time::{sleep, sleep_until, timeout},
};

pub(crate) use args::Args;
use client::Worker;
use report::Summary;

use crate::{metrics::Metrics, scenarios::Target, upstream::Stats};

struct Load {
    args: Args,
    target: Target,
    start: Instant,
    next: AtomicU64,
    summary: Mutex<Summary>,
}

impl Load {
    async fn worker(&self) -> Result<u64> {
        let args = &self.args;
        let planned = args.planned();
        let end = args
            .duration
            .map(|seconds| self.start + Duration::from_secs_f64(seconds));
        let mut client = Worker::new()?;
        loop {
            let index = self.next.fetch_add(1, Ordering::Relaxed);
            if planned.is_some_and(|n| index >= n) {
                break;
            }
            let due = if let Some(rate) = args.rps {
                let offset = Duration::try_from_secs_f64(index as f64 / f64::from(rate.get()))?;
                let due = self
                    .start
                    .checked_add(offset)
                    .context("计划发包时间超出范围")?;
                if due > Instant::now() {
                    sleep_until(due.into()).await;
                }
                Some(due)
            } else {
                None
            };
            let start = Instant::now();
            if end.is_some_and(|deadline| start >= deadline) {
                break;
            }
            let wait = due.map_or(Duration::ZERO, |t| start.saturating_duration_since(t));
            let (kind, cancel, disconnect) = args.scenario.plan(
                index,
                args.with_plugin,
                args.seed,
                args.cancel_rate,
                args.disconnect_rate,
            );
            let cancel_before_timeout = cancel && args.cancel_ms < args.timeout_ms.get();
            let budget = if cancel_before_timeout {
                args.cancel_ms
            } else {
                args.timeout_ms.get()
            };
            let response = client.execute(&self.target, kind, index + 1, disconnect, start);
            let result = timeout(Duration::from_millis(budget), response)
                .await
                .unwrap_or_else(|_| {
                    Err(if cancel_before_timeout {
                        "cancelled"
                    } else {
                        "timeout"
                    }
                    .to_owned())
                });
            let service = start.elapsed();
            let mut summary = self
                .summary
                .lock()
                .map_err(|_| anyhow::anyhow!("统计任务异常"))?;
            summary.cancel_planned += u64::from(cancel);
            summary.disconnect_planned += u64::from(disconnect);
            summary.total.observe(&result, wait, service)?;
            if let Some(metrics) = summary.kinds.get_mut(&kind) {
                metrics.observe(&result, wait, service)?;
            }
        }
        Ok(client.connections)
    }

    async fn drain(&self) -> Result<Stats> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let stats: Stats = self
                .target
                .http
                .get(format!("{}/benchmark/stats", self.args.upstream))
                .timeout(Duration::from_secs(5))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            ensure!(
                stats.run == self.target.plan.run,
                "上游批次已被替换，请串行运行"
            );
            if stats.active == 0 || Instant::now() >= deadline {
                return Ok(stats);
            }
            sleep(Duration::from_millis(25)).await;
        }
    }
}

pub(crate) async fn run(mut args: Args) -> Result<()> {
    args.validate()?;
    let target = args.prepare().await?;
    let mut kinds = BTreeMap::new();
    for &kind in args.scenario.breakdown(args.with_plugin) {
        kinds.insert(kind, Metrics::new()?);
    }
    let summary = Summary {
        total: Metrics::new()?,
        kinds,
        cancel_planned: 0,
        disconnect_planned: 0,
    };
    let workers = args
        .concurrency
        .get()
        .min(args.planned().unwrap_or(u64::MAX) as usize);
    let load = Arc::new(Load {
        args,
        target,
        start: Instant::now(),
        next: AtomicU64::new(0),
        summary: Mutex::new(summary),
    });
    let mut tasks = JoinSet::new();
    for _ in 0..workers {
        let load = load.clone();
        tasks.spawn(async move { load.worker().await });
    }
    let mut connections = 0;
    while let Some(done) = tasks.join_next().await {
        connections += done??;
    }
    if let Some(seconds) = load.args.duration {
        sleep_until((load.start + Duration::from_secs_f64(seconds)).into()).await;
    }
    let result = load
        .report(load.start.elapsed().as_secs_f64(), connections)
        .await?;
    println!("{result}");
    ensure!(
        result["problems"].as_array().is_some_and(Vec::is_empty),
        "压测未通过，请检查 problems"
    );
    Ok(())
}
