//! 独立进程直连受控上游，验证驱动协议、统计和退出状态，不依赖真实网关与账号

use std::{process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    time::timeout,
};
use uuid::Uuid;

fn command(subcommand: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cpr-bench"));
    command
        .arg(subcommand)
        .env_remove("CPR_BENCH_COOKIE")
        .env_remove("CPR_BENCH_KEY")
        .env("TOKIO_WORKER_THREADS", "2")
        .kill_on_drop(true);
    command
}

struct Fixture {
    child: Child,
    url: String,
}

impl Fixture {
    async fn start(options: &[&str]) -> Result<Self> {
        let mut child = command("upstream")
            .args(options)
            .stdout(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().context("上游启动输出不可用")?;
        let mut line = String::new();
        timeout(
            Duration::from_secs(10),
            BufReader::new(stdout).read_line(&mut line),
        )
        .await??;
        let address: Value = serde_json::from_str(&line)?;
        let url = address["url"].as_str().context("缺少上游地址")?.to_owned();
        ensure!(url.starts_with("http://127.0.0.1:"), "上游未使用回环地址");
        Ok(Self { child, url })
    }

    async fn drive(&self, options: &[&str], success: bool) -> Result<Value> {
        let key = Uuid::new_v4().to_string();
        let mut driver = command("request-driver");
        driver
            .args(["--gateway", &self.url, "--upstream", &self.url])
            .args(options)
            .env("CPR_BENCH_KEY", &key);
        let result = timeout(Duration::from_secs(20), driver.output()).await??;
        assert!(!String::from_utf8_lossy(&result.stdout).contains(&key));
        assert!(!String::from_utf8_lossy(&result.stderr).contains(&key));
        assert_eq!(result.status.success(), success);
        Ok(serde_json::from_slice(&result.stdout)?)
    }
}

#[tokio::test]
async fn validates_mixed_protocols_and_reuses_sockets_in_separate_batches() -> Result<()> {
    let mut fixture = Fixture::start(&["--bytes", "307", "--chunks", "5"]).await?;
    let mixed = fixture
        .drive(&["--scenario", "mixed", "--requests", "30"], true)
        .await?;
    assert_eq!(mixed["by_scenario"]["http"]["ok"], 8);
    assert_eq!(mixed["by_scenario"]["sse"]["ok"], 16);
    assert_eq!(mixed["by_scenario"]["ws"]["ok"], 6);
    assert_eq!(mixed["upstream"]["completed"], 30);
    assert_eq!(mixed["upstream"]["replays"], 0);
    assert!(mixed["first_token_p95_ms"].is_number());

    let ws = fixture
        .drive(
            &[
                "--scenario",
                "ws",
                "--requests",
                "5",
                "--concurrency",
                "1",
                "--expect-transport",
                "ws",
            ],
            true,
        )
        .await?;
    assert_eq!(ws["ok"], 5);
    assert_eq!(ws["ws_connections"], 1);
    assert_eq!(ws["upstream"]["ws_connections"], 1);
    assert_eq!(ws["upstream"]["requests"], 5);
    fixture.child.kill().await?;
    Ok(())
}

#[tokio::test]
async fn includes_queued_time_and_reports_unsent_arrivals() -> Result<()> {
    let mut fixture = Fixture::start(&["--first-token-ms", "30"]).await?;
    let timed = fixture
        .drive(
            &[
                "--scenario",
                "sse",
                "--requests",
                "4",
                "--rps",
                "500",
                "--concurrency",
                "1",
            ],
            true,
        )
        .await?;
    assert_eq!(timed["planned"], 4);
    assert_eq!(timed["dropped"], 0);
    assert!(
        timed["dispatch_wait_p95_ms"]
            .as_f64()
            .is_some_and(|ms| ms > 40.0)
    );
    assert!(timed["p95_ms"].as_f64().is_some_and(|ms| ms > 80.0));

    let overloaded = fixture
        .drive(
            &[
                "--scenario",
                "sse",
                "--duration",
                "0.1",
                "--rps",
                "500",
                "--concurrency",
                "1",
            ],
            false,
        )
        .await?;
    assert_eq!(overloaded["planned"], 50);
    assert!(overloaded["dropped"].as_u64().is_some_and(|n| n > 0));
    assert_eq!(overloaded["problems"][0], "missed_schedule");
    fixture.child.kill().await?;
    Ok(())
}

#[tokio::test]
async fn separates_intentional_disconnect_from_truncated_stream() -> Result<()> {
    let mut fixture = Fixture::start(&["--chunk-ms", "5", "--interrupt-after", "2"]).await?;
    let disconnected = fixture
        .drive(
            &[
                "--scenario",
                "ws",
                "--requests",
                "4",
                "--disconnect-rate",
                "1",
            ],
            true,
        )
        .await?;
    assert_eq!(disconnected["disconnected"], 4);
    assert_eq!(disconnected["failed"], 0);
    assert!(disconnected["p95_ms"].is_null());
    assert_eq!(disconnected["upstream"]["active"], 0);
    let error = fixture
        .drive(&["--scenario", "sse", "--requests", "2"], false)
        .await?;
    assert_eq!(error["failed"], 2);
    assert_eq!(error["upstream"]["aborted"], 2);
    assert_eq!(error["problems"][0], "request_failure");
    fixture.child.kill().await?;
    Ok(())
}

#[tokio::test]
async fn retry_requires_a_different_account_and_rejects_extra_replays() -> Result<()> {
    let mut fixture = Fixture::start(&[]).await?;
    let client = reqwest::Client::builder().no_proxy().build()?;
    let url = &fixture.url;
    let batch: Value = client
        .post(format!("{url}/benchmark/start"))
        .send()
        .await?
        .json()
        .await?;
    let run = batch["run"].as_str().context("缺少批次")?;
    for (serial, account, expected) in [
        (1, "a", 503),
        (1, "b", 200),
        (1, "b", 200),
        (2, "b", 503),
        (2, "b", 200),
    ] {
        let response=client.post(format!("{url}/{account}/v1/responses"))
            .json(&serde_json::json!({"input":format!("{run}_{serial}"),"model":"gpt-5.4","stream":false}))
            .send().await?;
        assert_eq!(response.status(), expected);
        if expected == 503 {
            assert_eq!(response.headers()["retry-after"], "300");
        }
        response.bytes().await?;
    }
    let stats: Value = client
        .get(format!("{url}/benchmark/stats"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(stats["switches"], 1);
    assert_eq!(stats["replays"], 2);
    assert_eq!(stats["errors"], 2);
    let no_switch = fixture
        .drive(&["--scenario", "retry", "--requests", "1"], false)
        .await?;
    assert_eq!(no_switch["problems"][0], "account_switch_mismatch");
    fixture.child.kill().await?;
    Ok(())
}

#[tokio::test]
async fn large_input_survives_http_and_short_input_is_rejected() -> Result<()> {
    let mut fixture = Fixture::start(&["--large-input"]).await?;
    let report = fixture
        .drive(
            &[
                "--scenario",
                "http",
                "--requests",
                "1",
                "--expect-transport",
                "http",
            ],
            true,
        )
        .await?;
    assert_eq!(report["ok"], 1);
    assert_eq!(report["upstream"]["completed"], 1);
    assert_eq!(report["fixture"]["large_input"], true);
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()?
        .post(format!("{}/v1/responses", fixture.url))
        .json(&serde_json::json!({"model":"gpt-5.4","stream":false,
          "input":format!("{}_2",report["upstream"]["run"].as_str().unwrap())}))
        .send()
        .await?;
    assert_eq!(response.status(), 400);
    fixture.child.kill().await?;
    Ok(())
}

#[tokio::test]
async fn middleware_timeout_rejects_an_unrelated_bad_gateway_response() -> Result<()> {
    let mut fixture = Fixture::start(&["--status", "502"]).await?;
    let report = fixture
        .drive(
            &["--scenario", "middleware-timeout", "--requests", "1"],
            false,
        )
        .await?;
    assert_eq!(report["errors"]["unexpected_middleware_error"], 1);
    assert!(
        report["problems"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("unexpected_upstream_request"))
    );
    fixture.child.kill().await?;
    Ok(())
}
