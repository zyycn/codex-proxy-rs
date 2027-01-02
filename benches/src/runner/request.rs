//! 同一轮复用网关和上游，按场景预热并独立计时。排空后才核对账本。

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{env, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    time::{sleep, timeout},
};

use super::{
    Plan, Quick,
    middleware::{Case, Fixture},
};
use crate::{environment::Gateway, metrics::Resources, scenarios::Scenario};

async fn upstream(p: &Plan, large: bool) -> Result<(Child, String)> {
    let mut cmd = Command::new(env::current_exe()?);
    cmd.kill_on_drop(true)
        .arg("upstream")
        .stdout(Stdio::piped());
    for (option, value) in [
        ("--first-byte-ms", p.first_byte_ms),
        ("--first-token-ms", p.first_token_ms),
        ("--chunk-ms", p.chunk_ms),
    ] {
        cmd.arg(option).arg(value.to_string());
    }
    for (option, value) in [
        ("--bytes", p.bytes),
        ("--chunks", p.chunks),
        ("--input-tokens", p.input_tokens),
        ("--output-tokens", p.output_tokens),
    ] {
        if let Some(v) = value {
            cmd.arg(option).arg(v.to_string());
        }
    }
    if large {
        cmd.arg("--large-input");
    }
    let mut child = cmd.spawn()?;
    let mut line = String::new();
    let mut reader = BufReader::new(child.stdout.take().context("缺少上游地址")?);
    timeout(Duration::from_secs(10), reader.read_line(&mut line)).await??;
    let ready: Value = serde_json::from_str(&line)?;
    let url = ready["url"].as_str().context("上游没有启动")?.to_owned();
    Ok((child, url))
}

struct Client<'a> {
    plan: &'a Plan,
    gateway: &'a Gateway,
    upstream: &'a str,
    plugin: bool,
}

impl Client<'_> {
    async fn run(&self, scenario: Scenario, warmup: bool) -> Result<Value> {
        let p = self.plan;
        let g = self.gateway;
        let mut cmd = Command::new(env::current_exe()?);
        cmd.kill_on_drop(true)
            .stderr(Stdio::inherit())
            .env("CPR_BENCH_KEY", &g.key)
            .env_remove("CPR_BENCH_COOKIE")
            .args([
                "request-driver",
                "--gateway",
                &g.url,
                "--upstream",
                self.upstream,
                "--scenario",
                scenario.as_str(),
                "--concurrency",
                &p.concurrency.to_string(),
            ]);
        if scenario == Scenario::Mixed && self.plugin {
            cmd.arg("--with-plugin")
                .env("CPR_BENCH_COOKIE", &g.admin.cookie);
        }
        if let Some(transport) = p.expected_transport(scenario) {
            cmd.args(["--expect-transport", transport]);
        }
        if warmup {
            cmd.arg("--requests").arg(p.warmup.to_string());
        } else {
            if let Some(seconds) = p.duration {
                cmd.arg("--duration").arg(seconds.to_string());
            } else {
                let n = p.request_count(scenario).context("缺少请求总数")?;
                cmd.arg("--requests").arg(n.to_string());
            }
            if let Some(rate) = p.rps {
                cmd.arg("--rps").arg(rate.to_string());
            }
            cmd.arg("--cancel-rate")
                .arg(p.cancel_rate.to_string())
                .arg("--disconnect-rate")
                .arg(p.disconnect_rate.to_string());
        }
        let result = cmd.output().await?;
        let mut report: Value = serde_json::from_slice(&result.stdout)
            .with_context(|| format!("{} 进程未返回有效报告", scenario.as_str()))?;
        report["passed"] = json!(result.status.success());
        Ok(report)
    }
}

pub(super) async fn run(binary: &Path, p: &Plan, setup: &Quick) -> Result<Value> {
    execute(binary, p, setup.plugin.as_deref(), None).await
}

pub(super) async fn execute(
    binary: &Path,
    p: &Plan,
    plugin: Option<&Path>,
    fixture: Option<&Fixture<'_>>,
) -> Result<Value> {
    let (mut server, url) = upstream(p, fixture.is_some_and(|f| f.case == Case::Large)).await?;
    let transport = if p.websocket_upstream == Some(true) {
        "prefer_websocket"
    } else {
        "http"
    };
    let retry = p.scenarios == [Scenario::Retry];
    let gateway = Gateway::start(
        binary,
        &url,
        transport,
        plugin,
        p.concurrency.max(16),
        retry,
    )
    .await?;
    if let Some(f) = fixture {
        f.install(&gateway.admin).await?;
    }
    let client = Client {
        plan: p,
        gateway: &gateway,
        upstream: &url,
        plugin: plugin.is_some(),
    };
    let mut results = Vec::new();
    let mut warmups = Vec::new();
    let pid = gateway.pid()?;
    let mut resources = Resources::new(fixture.is_some());
    resources.sample(pid).await;
    for &scenario in &p.scenarios {
        eprintln!("请求基准 · {}", scenario.as_str());
        // 样例任务保存数量有上限，不在同一实例预热创建任务。
        if p.warmup > 0 && scenario != Scenario::PluginJob {
            let warmup = client.run(scenario, true).await?;
            let passed = warmup["passed"] == true;
            warmups.push(warmup);
            if !passed {
                break;
            }
        }
        let driver = async {
            let batch = client.run(scenario, false);
            if let Some(f) = fixture {
                f.measure(&gateway.admin, batch).await
            } else {
                batch.await
            }
        };
        let interval = if fixture.is_some() {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(5)
        };
        tokio::pin!(driver);
        let row = loop {
            tokio::select! {
                row=&mut driver=>break row?,
                ()=sleep(interval)=>resources.sample(pid).await,
            }
        };
        let passed = row["passed"] == true;
        results.push(row);
        if !passed {
            break;
        }
    }
    resources.sample(pid).await;
    let mut totals = gateway.finish().await?;
    server.kill().await?;
    // 请求与账本同时丢失时，两表相互核对无法发现。用独立客户端计数约束总量。
    let mut minimum = 0;
    let mut maximum = 0;
    for batch in warmups.iter().chain(&results) {
        let (lower, upper) = request_bounds(batch)?;
        minimum += lower;
        maximum += upper;
    }
    totals["expected_min"] = json!(minimum);
    totals["expected_max"] = json!(maximum);
    let recorded = totals["requests"].as_u64().context("缺少落库请求数")?;
    let ok = (minimum..=maximum).contains(&recorded)
        && totals["charge_events"] == recorded
        && (!retry || totals["attempts"] == recorded.saturating_mul(2))
        && results.len() == p.scenarios.len()
        && results.iter().all(|r| r["passed"] == true)
        && totals["request_leases"] == 0
        && totals["running"] == 0
        && totals["billing_mismatches"] == 0;
    Ok(
        json!({"passed":ok,"results":results,"warmups":warmups,"resources":resources.finish(),"totals":totals}),
    )
}

// 取消可能发生在准入前或准入后。未中止的成功操作必须有记录，管理查询除外。
fn request_bounds(batch: &Value) -> Result<(u64, u64)> {
    let ok = batch["ok"].as_u64().context("缺少成功数")?;
    let issued = batch["requests"].as_u64().context("缺少请求数")?;
    let scenario = Scenario::deserialize(&batch["scenario"])?;
    Ok(match scenario {
        Scenario::MiddlewareTimeout => (0, 0),
        Scenario::PluginJob => (ok * 2, issued * 2),
        // 样例 WebSocket 以连接计费。握手期间取消可能已到达网关。
        Scenario::PluginWs => {
            let connections = batch["ws_connections"].as_u64().context("缺少连接数")?;
            (connections, connections + issued - ok)
        }
        Scenario::Mixed => {
            let admin = &batch["by_scenario"]["admin"];
            (
                ok - admin["ok"].as_u64().unwrap_or(0),
                issued - admin["requests"].as_u64().unwrap_or(0),
            )
        }
        _ => (ok, issued),
    })
}
