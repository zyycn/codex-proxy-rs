//! 汇总驱动各场景的成功、失败与可控中止，输出负载和上游核对结果

use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::{Value, json};

use super::Load;
use crate::{metrics::Metrics, scenarios::Scenario};

pub(super) struct Summary {
    pub(super) total: Metrics,
    pub(super) kinds: BTreeMap<Scenario, Metrics>,
    pub(super) cancel_planned: u64,
    pub(super) disconnect_planned: u64,
}

impl Load {
    pub(super) async fn report(&self, elapsed: f64, connections: u64) -> Result<Value> {
        let upstream = self.drain().await?;
        let summary = self
            .summary
            .lock()
            .map_err(|_| anyhow::anyhow!("统计任务异常"))?;
        let counts = &summary.total.counts;
        let mut report = summary.total.report()?;
        let mut breakdown = BTreeMap::new();
        for (kind, metrics) in &summary.kinds {
            breakdown.insert(*kind, metrics.report()?);
        }
        let planned = self.args.planned().unwrap_or(counts.requests);
        let dropped = planned.saturating_sub(counts.requests);
        let mut problems = Vec::new();
        if dropped != 0 {
            problems.push("missed_schedule");
        }
        if counts.requests == 0 {
            problems.push("no_requests");
        }
        if counts.failed != 0 {
            problems.push("request_failure");
        }
        let totals = if !summary.kinds.is_empty() {
            summary
                .kinds
                .iter()
                .filter(|(kind, _)| kind.generates())
                .map(|(_, metrics)| &metrics.counts)
                .fold((0, 0, 0), |(requests, ok, disconnected), c| {
                    (
                        requests + c.requests,
                        ok + c.ok,
                        disconnected + c.disconnected,
                    )
                })
        } else {
            (counts.requests, counts.ok, counts.disconnected)
        };

        self.args.scenario.check_upstream(
            &upstream,
            totals,
            self.args.with_plugin,
            self.args.expect_transport.as_deref(),
            &mut problems,
        );
        report["scenario"] = json!(self.args.scenario);
        report["settings"] = json!(self.args);
        report["elapsed_s"] = json!(elapsed);
        report["rps"] = json!(counts.ok as f64 / elapsed);
        report["attempts_per_s"] = json!(counts.requests as f64 / elapsed);
        report["planned"] = json!(planned);
        report["dropped"] = json!(dropped);
        report["ws_connections"] = json!(connections);
        report["cancel_planned"] = json!(summary.cancel_planned);
        report["disconnect_planned"] = json!(summary.disconnect_planned);
        report["by_scenario"] = json!(breakdown);
        report["fixture"] = json!(self.target.plan.config);
        report["upstream"] = json!(upstream);
        report["problems"] = json!(problems);
        Ok(report)
    }
}
