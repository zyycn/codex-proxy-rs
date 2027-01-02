//! 只采集 Runtime 写泵的出站计量和对端确认的取消耗时

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{Layer, prelude::*};

pub(super) struct Observations {
    writes: UnboundedReceiver<(u64, Timing)>,
    cancellations: UnboundedReceiver<u64>,
}

struct Listener {
    writes: UnboundedSender<(u64, Timing)>,
    cancellations: UnboundedSender<u64>,
}

enum Timing {
    Outbound {
        encode_us: u64,
        order_wait_us: u64,
        budget_wait_us: u64,
    },
    Started {
        queue_us: u64,
    },
}

#[derive(Default)]
struct Fields {
    outbound: bool,
    started: bool,
    acknowledged: bool,
    payload_bytes: Option<u64>,
    encode_us: Option<u64>,
    order_wait_us: Option<u64>,
    budget_wait_us: Option<u64>,
    queue_us: Option<u64>,
    cancellation_us: Option<u64>,
}

impl Fields {
    // 缺项时由 collect 的样本数校验报错，不能把缺失的观测当成零等待
    fn timing(&self) -> Option<(u64, Timing)> {
        let timing = if self.outbound {
            Timing::Outbound {
                encode_us: self.encode_us?,
                order_wait_us: self.order_wait_us?,
                budget_wait_us: self.budget_wait_us?,
            }
        } else if self.started {
            Timing::Started {
                queue_us: self.queue_us?,
            }
        } else {
            return None;
        };
        Some((self.payload_bytes?, timing))
    }
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "event" {
            self.outbound = value == "plugin.rpc.outbound";
            self.started = value == "plugin.rpc.write_started";
            self.acknowledged = value == "plugin.rpc.cancellation_acknowledged";
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "payload_bytes" => self.payload_bytes = Some(value),
            "encode_us" => self.encode_us = Some(value),
            "order_wait_us" => self.order_wait_us = Some(value),
            "budget_wait_us" => self.budget_wait_us = Some(value),
            "queue_us" => self.queue_us = Some(value),
            "cancellation_us" => self.cancellation_us = Some(value),
            _ => {}
        }
    }

    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

impl<S: Subscriber> Layer<S> for Listener {
    fn on_event(&self, event: &Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        if let Some(sample) = fields.timing() {
            let _ = self.writes.send(sample);
        }
        if fields.acknowledged
            && let Some(elapsed) = fields.cancellation_us
        {
            let _ = self.cancellations.send(elapsed);
        }
    }
}

pub(super) fn listen() -> Result<Observations> {
    let (writes, write_rx) = mpsc::unbounded_channel();
    let (cancellations, cancel_rx) = mpsc::unbounded_channel();
    let filter = tracing_subscriber::filter::filter_fn(|meta| {
        meta.target().starts_with("gateway_plugin_runtime::rpc::")
            && (meta.fields().field("encode_us").is_some()
                || meta.fields().field("queue_us").is_some()
                || meta.fields().field("cancellation_us").is_some())
    });
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(
            Listener {
                writes,
                cancellations,
            }
            .with_filter(filter),
        ),
    )?;
    Ok(Observations {
        writes: write_rx,
        cancellations: cancel_rx,
    })
}

impl Observations {
    pub(super) async fn cancellation_ms(&mut self) -> Result<f64> {
        let elapsed = tokio::time::timeout(Duration::from_secs(10), self.cancellations.recv())
            .await
            .context("未收到取消确认")?
            .context("观测已停止")?;
        Ok(elapsed as f64 / 1000.0)
    }

    pub(super) fn reset(&mut self) {
        while self.writes.try_recv().is_ok() {}
    }

    pub(super) fn collect(&mut self, count: usize, mixed: bool) -> Result<Value> {
        let mut bytes = 0;
        let mut encode = Vec::with_capacity(count);
        let mut order = Vec::with_capacity(count);
        let mut budget = Vec::with_capacity(count);
        let mut queue = Vec::with_capacity(count);
        // 首写顺序可与入队顺序不同。按逻辑 Call 的完整载荷分别筛选两类事件
        while let Ok((payload_bytes, timing)) = self.writes.try_recv() {
            if mixed && payload_bytes >= super::MIB as u64 {
                continue;
            }
            match timing {
                Timing::Outbound {
                    encode_us,
                    order_wait_us,
                    budget_wait_us,
                } => {
                    bytes += payload_bytes;
                    encode.push(encode_us);
                    order.push(order_wait_us);
                    budget.push(budget_wait_us);
                }
                Timing::Started { queue_us } => queue.push(queue_us),
            }
        }
        ensure!(
            encode.len() == count && queue.len() == count,
            "出站观测 {} 次、首写观测 {} 次，与实际请求数 {count} 不符",
            encode.len(),
            queue.len()
        );
        encode.sort_unstable();
        order.sort_unstable();
        budget.sort_unstable();
        queue.sort_unstable();
        Ok(json!({
            "bytes_per_op": bytes / count as u64,
            "encode_p95_us": percentile(&encode, 95),
            "order_wait_p99_us": percentile(&order, 99),
            "budget_wait_p95_us": percentile(&budget, 95),
            "budget_wait_p99_us": percentile(&budget, 99),
            "queue_p99_us": percentile(&queue, 99)
        }))
    }
}

pub(super) fn percentile<T: Copy>(sorted: &[T], p: usize) -> T {
    sorted[(sorted.len() * p).div_ceil(100) - 1]
}

#[derive(Default, serde::Serialize)]
pub(super) struct Memory {
    host_peak_rss_kib: Option<u64>,
    plugin_peak_rss_kib: Option<u64>,
}

impl Memory {
    pub(super) async fn sample(&mut self, child: u32) {
        loop {
            self.snapshot(child).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub(super) async fn snapshot(&mut self, child: u32) {
        let host = std::process::id();
        let ids = format!("{host},{child}");
        let output = tokio::process::Command::new("ps")
            .args(["-o", "pid=,rss=", "-p", &ids])
            .kill_on_drop(true)
            .output()
            .await;
        if let Ok(data) = output {
            for line in String::from_utf8_lossy(&data.stdout).lines() {
                let mut fields = line.split_whitespace();
                let Some(pid) = fields.next().and_then(|v| v.parse::<u32>().ok()) else {
                    continue;
                };
                let rss = fields.next().and_then(|v| v.parse().ok());
                if pid == host {
                    self.host_peak_rss_kib = self.host_peak_rss_kib.max(rss)
                }
                if pid == child {
                    self.plugin_peak_rss_kib = self.plugin_peak_rss_kib.max(rss)
                }
            }
        }
    }
}
