//! 延迟按微秒记录到有界直方图，主动取消、断连和失败均不计入成功样本

use std::{collections::BTreeMap, time::Duration};

use anyhow::Result;
use hdrhistogram::Histogram;
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Default)]
pub(crate) struct Timing {
    pub frame: Option<Duration>,
    pub token: Option<Duration>,
}

#[derive(Default, Serialize)]
pub(crate) struct Counts {
    pub requests: u64,
    pub ok: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub disconnected: u64,
    errors: BTreeMap<String, u64>,
}

pub(crate) struct Metrics {
    pub counts: Counts,
    elapsed: Histogram<u64>,
    wait: Histogram<u64>,
    service: Histogram<u64>,
    frame: Histogram<u64>,
    token: Histogram<u64>,
}

fn record(hist: &mut Histogram<u64>, time: Duration) -> Result<()> {
    hist.record(u64::try_from(time.as_micros())?)?;
    Ok(())
}

fn percentile(hist: &Histogram<u64>, fraction: f64) -> Option<f64> {
    (!hist.is_empty()).then(|| hist.value_at_quantile(fraction) as f64 / 1000.0)
}

impl Metrics {
    pub fn new() -> Result<Self> {
        Ok(Self {
            counts: Counts::default(),
            elapsed: Histogram::new(3)?,
            wait: Histogram::new(3)?,
            service: Histogram::new(3)?,
            frame: Histogram::new(3)?,
            token: Histogram::new(3)?,
        })
    }

    pub fn observe(
        &mut self,
        result: &Result<Timing, String>,
        wait: Duration,
        service: Duration,
    ) -> Result<()> {
        let counts = &mut self.counts;
        counts.requests += 1;
        record(&mut self.wait, wait)?;
        match result {
            Ok(timing) => {
                counts.ok += 1;
                record(&mut self.elapsed, wait + service)?;
                record(&mut self.service, service)?;
                if let Some(time) = timing.frame {
                    record(&mut self.frame, wait + time)?;
                }
                if let Some(time) = timing.token {
                    record(&mut self.token, wait + time)?;
                }
            }
            Err(reason) if reason == "cancelled" => counts.cancelled += 1,
            Err(reason) if reason == "disconnected" => counts.disconnected += 1,
            Err(reason) => {
                counts.failed += 1;
                *counts.errors.entry(reason.clone()).or_default() += 1;
            }
        }
        Ok(())
    }

    pub fn report(&self) -> Result<Value> {
        let mut report = serde_json::to_value(&self.counts)?;
        report["p50_ms"] = json!(percentile(&self.elapsed, 0.50));
        report["p95_ms"] = json!(percentile(&self.elapsed, 0.95));
        report["p99_ms"] = json!(percentile(&self.elapsed, 0.99));
        report["dispatch_wait_p95_ms"] = json!(percentile(&self.wait, 0.95));
        report["service_p95_ms"] = json!(percentile(&self.service, 0.95));
        report["first_frame_p95_ms"] = json!(percentile(&self.frame, 0.95));
        report["first_token_p95_ms"] = json!(percentile(&self.token, 0.95));
        Ok(report)
    }
}
