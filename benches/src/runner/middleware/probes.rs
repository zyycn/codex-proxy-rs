//! 负载期持续发布实例配置，测量结束后核对插件计数与宿主排空状态

use std::{
    fs,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{sync::oneshot, time::sleep};

use super::{Case, Fixture};
use crate::environment::Admin;

#[derive(Default, Deserialize)]
struct Sample {
    allocations: u64,
    allocated_bytes: u64,
    received: u64,
    sent: u64,
    calls: u64,
    completed: u64,
    cancelled: u64,
}

impl Fixture<'_> {
    fn sample(&self) -> Result<Sample> {
        let mut total = Sample::default();
        for entry in fs::read_dir(self.directory)? {
            let path = entry?.path();
            if path.extension().is_some_and(|s| s == "json") {
                let sample: Sample = serde_json::from_slice(&fs::read(path)?)?;
                total.allocations += sample.allocations;
                total.allocated_bytes += sample.allocated_bytes;
                total.received += sample.received;
                total.sent += sample.sent;
                total.calls += sample.calls;
                total.completed += sample.completed;
                total.cancelled += sample.cancelled;
            }
        }
        Ok(total)
    }

    async fn reload(
        &self,
        admin: &Admin,
        mut stop: oneshot::Receiver<()>,
        start: u64,
    ) -> Result<u64> {
        let mut updates = 0;
        loop {
            tokio::select! {
                _ = &mut stop => return Ok(updates),
                () = sleep(Duration::from_millis(200)) => {}
            }
            if updates == 0 && self.sample()?.calls == start {
                continue;
            }
            let instances = admin.instances().await?;
            let current = instances.first().context("缺少更新实例")?;
            self.enable(admin, current, 1, updates + 1).await?;
            let instances = admin.instances().await?;
            let next = instances.first().context("发布后缺少更新实例")?;
            ensure!(
                next["running"] == true
                    && next["runtime"]["actualRevision"] == next["revision"]
                    && next["revision"] != current["revision"]
                    && next["configuration"]["epoch"] == updates + 1,
                "更新未发布"
            );
            if stop.try_recv().is_ok() {
                return Ok(updates);
            }
            updates += 1;
        }
    }

    async fn drained(&self, admin: &Admin) -> Result<bool> {
        let instances = admin.instances().await?;
        Ok(instances.len() == self.case.layers()
            && instances.iter().all(|instance| {
                let runtime = &instance["runtime"];
                let load = &runtime["load"];
                runtime["drainingRevisions"]
                    .as_array()
                    .is_some_and(Vec::is_empty)
                    && if self.case == Case::Disabled {
                        runtime["status"] == "disabled" && load.is_null()
                    } else {
                        runtime["status"] == "running"
                            && runtime["actualRevision"] == instance["revision"]
                            && [
                                "activeCalls",
                                "executingCalls",
                                "queuedCalls",
                                "resumingCalls",
                                "pendingCallbacks",
                                "activeStreams",
                            ]
                            .iter()
                            .all(|&key| load[key] == 0)
                    }
            }))
    }

    async fn wait_for_drain(&self, admin: &Admin) -> Result<bool> {
        let start = Instant::now();
        while !self.drained(admin).await? {
            if start.elapsed() >= Duration::from_secs(5) {
                return Ok(false);
            }
            sleep(Duration::from_millis(10)).await;
        }
        Ok(true)
    }

    pub(in crate::runner) async fn measure(
        &self,
        admin: &Admin,
        batch: impl Future<Output = Result<Value>>,
    ) -> Result<Value> {
        // SDK 每 20 ms 落一次快照，预热结束后等到会话归零再取差值
        ensure!(self.wait_for_drain(admin).await?, "预热结束仍有在途调用");
        sleep(Duration::from_millis(60)).await;
        let before = self.sample()?;
        let (mut row, updates) = if self.case == Case::Reload {
            let (send, stop) = oneshot::channel();
            let drive = async {
                let result = batch.await;
                let _ = send.send(());
                result
            };
            tokio::try_join!(drive, self.reload(admin, stop, before.calls))?
        } else {
            (batch.await?, 0)
        };

        let start = Instant::now();
        let drained = self.wait_for_drain(admin).await?;
        let drain_ms = start.elapsed().as_secs_f64() * 1000.;
        sleep(Duration::from_millis(60)).await;
        let after = self.sample()?;
        let requests = row["requests"].as_u64().context("缺少请求数")?;
        let layers = match self.case {
            Case::Disabled | Case::Unmatched => 0,
            _ => self.case.layers() as u64,
        };
        ensure!(requests > 0, "没有有效样本");
        let allocations = after.allocations - before.allocations;
        let allocated = after.allocated_bytes - before.allocated_bytes;
        let calls = after.calls - before.calls;
        let cancelled = after.cancelled - before.cancelled;
        let completed = after.completed - before.completed;
        let received = after.received - before.received;
        let sent = after.sent - before.sent;
        let expected = layers * requests;
        let timeout = self.case == Case::Timeout;
        let peak = row["upstream"]["peak_active"].as_u64();
        let problems = row["problems"].as_array_mut().context("缺少驱动检查结果")?;
        if calls != expected
            || completed + cancelled != calls
            || cancelled != if timeout { expected } else { 0 }
        {
            problems.push(json!("middleware_call_mismatch"));
        }
        if !drained {
            problems.push(json!("middleware_busy"));
        }
        if self.case == Case::Reload && updates < 2 {
            problems.push(json!("insufficient_updates"));
        }
        if self.case == Case::Sse100 && peak != Some(100) {
            problems.push(json!("insufficient_sse_concurrency"));
        }
        if !problems.is_empty() {
            row["passed"] = json!(false);
        }
        row["middleware"] = json!({
            "handler_allocations_per_request":allocations as f64 / requests as f64,
            "handler_allocated_bytes_per_request":allocated as f64 / requests as f64,
            "expected_calls":expected,"calls":calls,"completed":completed,"cancelled":cancelled,
            "received_bytes":received,"sent_bytes":sent,"updates":updates,"drain_ms":drain_ms,"drained":drained
        });
        row["bytes_per_op"] = json!((received + sent) as f64 / requests.max(1) as f64);
        Ok(row)
    }
}
